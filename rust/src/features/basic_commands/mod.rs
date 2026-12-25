//! `/iz rip`, `/iz del` and the `purge_messages` shortcut.
use crate::framework::Registry;

mod part1;
mod part2;

pub fn register(reg: &mut Registry) {
    part1::register(reg);
    part2::register(reg);
}
