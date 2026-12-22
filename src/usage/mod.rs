pub mod kills;
pub mod observe;
pub mod process;
pub mod store;
pub mod system;
pub mod titles;
pub mod view;
pub mod web;

use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> i64 {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).expect("the clock is after 1970");
    i64::try_from(elapsed.as_secs()).expect("the clock is before the year 292277026596")
}
