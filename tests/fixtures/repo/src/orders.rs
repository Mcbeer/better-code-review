use crate::billing;

pub fn orders() -> u32 {
    billing::total(&[1])
}
