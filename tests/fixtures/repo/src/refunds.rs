use crate::billing;

pub fn refunds() -> u32 {
    billing::total(&[1])
}
