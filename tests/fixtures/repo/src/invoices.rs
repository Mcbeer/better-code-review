use crate::billing;

pub fn invoices() -> u32 {
    billing::total(&[1])
}
