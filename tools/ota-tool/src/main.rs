//! `ota-tool`: OTA release signing for the warren-well tank firmware.
//!
//! ```text
//! ota-tool keygen  [--key FILE] [--pub-dir DIR]     create the signing key (once)
//! ota-tool pubkey  [--key FILE] [--pub-dir DIR]     (re)write the public key files
//! ota-tool sign    APP.bin -o OUT.wwota [--key FILE] [--pub-dir DIR]
//! ota-tool inspect FILE.wwota [--pub-dir DIR]        print and verify a release
//! ```
//!
//! The private key file holds the 32-byte Ed25519 seed as hex. Default path
//! `~/.config/warren-well/ota-signing-key`, override with `--key` or
//! `WW_OTA_KEY_FILE`. The tool never prints it. Public keys go to
//! `keys/ota-release-ed25519.pub.{hex,pem}` (committed; the firmware bakes
//! the hex one in). See docs/OTA.md.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use ed25519_dalek::{Signer as _, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};
use tank_core::ota::{self, HEADER_LEN, Header, SIGNED_LEN};

const PUB_STEM: &str = "ota-release-ed25519.pub";
/// DER prefix of an Ed25519 SubjectPublicKeyInfo (RFC 8410).
const SPKI_PREFIX: [u8; 12] = [0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
/// ESP-IDF app image: magic byte, and the app descriptor right after the
/// image header (24 bytes) and the first segment header (8 bytes).
const IMAGE_MAGIC: u8 = 0xE9;
const APP_DESC_OFFSET: usize = 0x20;
const APP_DESC_MAGIC: u32 = 0xABCD_5432;
/// Slot size from partitions.csv.
const SLOT_SIZE: usize = 0x40_0000;

type Result<T> = std::result::Result<T, String>;

fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ota-tool: {e}");
            ExitCode::FAILURE
        }
    }
}

struct Opts {
    positional: Vec<String>,
    key: PathBuf,
    pub_dir: PathBuf,
    out: Option<PathBuf>,
}

fn parse(args: Vec<String>) -> Result<Opts> {
    let mut o = Opts {
        positional: vec![],
        key: default_key_path()?,
        pub_dir: PathBuf::from("keys"),
        out: None,
    };
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut val = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "--key" => o.key = PathBuf::from(val("--key")?),
            "--pub-dir" => o.pub_dir = PathBuf::from(val("--pub-dir")?),
            "-o" | "--out" => o.out = Some(PathBuf::from(val("-o")?)),
            s if s.starts_with('-') => return Err(format!("unknown option {s}")),
            _ => o.positional.push(a),
        }
    }
    Ok(o)
}

fn default_key_path() -> Result<PathBuf> {
    if let Ok(p) = std::env::var("WW_OTA_KEY_FILE") {
        return Ok(PathBuf::from(p));
    }
    let home = std::env::var("HOME").map_err(|_| "HOME not set")?;
    Ok(Path::new(&home).join(".config/warren-well/ota-signing-key"))
}

fn run(args: Vec<String>) -> Result<()> {
    let (cmd, rest) = args.split_first().ok_or_else(usage)?;
    let o = parse(rest.to_vec())?;
    match cmd.as_str() {
        "keygen" => keygen(&o),
        "pubkey" => {
            let sk = load_key(&o.key)?;
            write_public(&sk.verifying_key(), &o.pub_dir)
        }
        "sign" => sign(&o),
        "inspect" => inspect(&o),
        _ => Err(usage()),
    }
}

fn usage() -> String {
    "usage: ota-tool keygen|pubkey|sign APP.bin -o OUT.wwota|inspect FILE.wwota [--key FILE] [--pub-dir DIR]".into()
}

fn keygen(o: &Opts) -> Result<()> {
    if o.key.exists() {
        return Err(format!("{} already exists; refusing to overwrite a signing key", o.key.display()));
    }
    let mut seed = [0u8; 32];
    getrandom::getrandom(&mut seed).map_err(|e| format!("random: {e}"))?;
    let sk = SigningKey::from_bytes(&seed);
    if let Some(dir) = o.key.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&o.key)
        .map_err(|e| format!("{}: {e}", o.key.display()))?;
    writeln!(f, "{}", hex(&seed)).map_err(|e| e.to_string())?;
    println!("signing key written to {} (mode 0600). Back it up; never commit it.", o.key.display());
    write_public(&sk.verifying_key(), &o.pub_dir)
}

fn load_key(path: &Path) -> Result<SigningKey> {
    let meta = fs::metadata(path).map_err(|e| format!("{}: {e} (run `ota-tool keygen` once)", path.display()))?;
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(format!("{} is readable by others; chmod 600 it", path.display()));
    }
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let seed: [u8; 32] = unhex(text.trim())
        .and_then(|v| v.try_into().ok())
        .ok_or_else(|| format!("{} is not a 32-byte hex seed", path.display()))?;
    Ok(SigningKey::from_bytes(&seed))
}

fn write_public(vk: &VerifyingKey, dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let pk = vk.to_bytes();
    let hex_path = dir.join(format!("{PUB_STEM}.hex"));
    let pem_path = dir.join(format!("{PUB_STEM}.pem"));
    fs::write(&hex_path, format!("{}\n", hex(&pk))).map_err(|e| e.to_string())?;
    let mut der = SPKI_PREFIX.to_vec();
    der.extend_from_slice(&pk);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&der);
    fs::write(&pem_path, format!("-----BEGIN PUBLIC KEY-----\n{b64}\n-----END PUBLIC KEY-----\n")).map_err(|e| e.to_string())?;
    println!("public key: {} and {}", hex_path.display(), pem_path.display());
    println!("key_id:     {}", hex(&ota::key_id(&pk)));
    Ok(())
}

fn trusted_keys(dir: &Path) -> Vec<[u8; 32]> {
    let Ok(rd) = fs::read_dir(dir) else { return vec![] };
    rd.filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".pub.hex"))
        .filter_map(|e| fs::read_to_string(e.path()).ok())
        .filter_map(|t| unhex(t.trim()).and_then(|v| v.try_into().ok()))
        .collect()
}

/// Version string from the ESP-IDF app descriptor of an `espflash save-image` output.
fn app_version(image: &[u8]) -> Result<String> {
    if image.first() != Some(&IMAGE_MAGIC) {
        return Err("not an ESP-IDF app image (expected `espflash save-image` output, magic 0xE9)".into());
    }
    let d = image.get(APP_DESC_OFFSET..APP_DESC_OFFSET + 0x50).ok_or("image too short")?;
    if u32::from_le_bytes(d[0..4].try_into().unwrap()) != APP_DESC_MAGIC {
        return Err("app descriptor not found at 0x20 (esp_app_desc! missing?)".into());
    }
    let field = |b: &[u8]| String::from_utf8_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())]).into_owned();
    let project = field(&d[0x30..0x50]);
    if project != "water_meter" {
        return Err(format!("app descriptor names project '{project}', expected 'water_meter'"));
    }
    Ok(field(&d[0x10..0x30]))
}

fn sign(o: &Opts) -> Result<()> {
    let [input] = o.positional.as_slice() else { return Err(usage()) };
    let out = o.out.as_ref().ok_or("sign needs -o OUT.wwota")?;
    let image = fs::read(input).map_err(|e| format!("{input}: {e}"))?;
    if image.len() > SLOT_SIZE {
        return Err(format!("image is {} bytes, slot holds {SLOT_SIZE}", image.len()));
    }
    let version = app_version(&image)?;
    let code = ota::version_code(&version)
        .ok_or(format!("version '{version}' is not x.y.z with parts < 1000 (set it in Cargo.toml)"))?;
    let sk = load_key(&o.key)?;
    let pk = sk.verifying_key().to_bytes();
    let trusted = trusted_keys(&o.pub_dir);
    if !trusted.contains(&pk) {
        return Err(format!(
            "the signing key's public key is not in {}/*.pub.hex, so the firmware would reject this release",
            o.pub_dir.display()
        ));
    }
    let mut v = heapless::String::new();
    let _ = v.push_str(&version);
    let header = Header {
        flags: 0,
        version: v,
        version_code: code,
        image_size: image.len() as u32,
        image_sha256: Sha256::digest(&image).into(),
        build_unix: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        key_id: ota::key_id(&pk),
    };
    let mut raw = header.encode_unsigned();
    let sig = sk.sign(&raw[..SIGNED_LEN]);
    raw[SIGNED_LEN..].copy_from_slice(&sig.to_bytes());
    ota::verify_signature(&raw, &trusted).map_err(|e| format!("self-check failed: {}", e.name()))?;
    let mut file = raw.to_vec();
    file.extend_from_slice(&image);
    if let Some(dir) = out.parent() {
        let _ = fs::create_dir_all(dir);
    }
    fs::write(out, &file).map_err(|e| format!("{}: {e}", out.display()))?;
    println!("wrote {}", out.display());
    describe(&file, &trusted)
}

fn inspect(o: &Opts) -> Result<()> {
    let [input] = o.positional.as_slice() else { return Err(usage()) };
    let file = fs::read(input).map_err(|e| format!("{input}: {e}"))?;
    describe(&file, &trusted_keys(&o.pub_dir))
}

fn describe(file: &[u8], trusted: &[[u8; 32]]) -> Result<()> {
    let raw: &[u8; HEADER_LEN] = file.get(..HEADER_LEN).and_then(|s| s.try_into().ok()).ok_or("file shorter than the header")?;
    let h = Header::parse(raw).map_err(|e| format!("header: {}", e.name()))?;
    let image = &file[HEADER_LEN..];
    println!("product       warren-well-tank / esp32c6");
    println!("version       {} (version_code {})", h.version, h.version_code);
    println!("image_size    {}", h.image_size);
    println!("image_sha256  {}", hex(&h.image_sha256));
    println!("file_size     {}", file.len());
    println!("file_sha256   {}", hex(&Sha256::digest(file)));
    println!("key_id        {}", hex(&h.key_id));
    println!("build_unix    {}", h.build_unix);
    let mut ok = true;
    if image.len() != h.image_size as usize {
        println!("ERROR         image is {} bytes, header says {}", image.len(), h.image_size);
        ok = false;
    } else if Sha256::digest(image).as_slice() != h.image_sha256 {
        println!("ERROR         image_sha256 does not match the image");
        ok = false;
    }
    match ota::verify_signature(raw, trusted) {
        Ok(()) => println!("signature     ok"),
        Err(_) => {
            println!("signature     NOT VALID for any key in keys/*.pub.hex");
            ok = false;
        }
    }
    if ok { Ok(()) } else { Err("release is not valid".into()) }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}
