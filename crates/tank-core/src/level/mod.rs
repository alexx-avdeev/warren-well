//! Level pipeline: raw sensor reading → filtered distance → tank level → state.
//!
//! `pwm_echo` decodes the trigger/echo module the firmware drives today;
//! `a02yyuw` is the UART frame codec for the DFRobot A02YYUW, kept with its
//! tests but not wired into the firmware.

pub mod a02yyuw;
pub mod filter;
pub mod pwm_echo;
pub mod state;
pub mod tank;

pub use state::{Event, LevelState, StateMachine};
pub use tank::{Level, Tank};
