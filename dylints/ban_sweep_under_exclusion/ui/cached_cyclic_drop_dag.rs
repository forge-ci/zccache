// compile-flags: --edition=2021
#![allow(dead_code)]
use std::sync::RwLockWriteGuard as Guard;
struct DagSweep;
impl Drop for DagSweep {
    fn drop(&mut self) {
        let _ = std::fs::read_dir("owned-cache");
    }
}
struct DagCycleA(Option<Box<DagCycleB>>, DagSweep);
struct DagCycleB(Option<Box<DagCycleA>>);
macro_rules! dag_layers {
    ($(($name:ident, $next:ident)),* $(,)?) => {
        $(struct $name(Option<Box<$next>>, Option<Box<$next>>);)*
    };
}
dag_layers!(
    (Dag0, Dag1), (Dag1, Dag2), (Dag2, Dag3), (Dag3, Dag4),
    (Dag4, Dag5), (Dag5, Dag6), (Dag6, Dag7), (Dag7, Dag8),
    (Dag8, Dag9), (Dag9, Dag10), (Dag10, Dag11), (Dag11, Dag12),
    (Dag12, Dag13), (Dag13, Dag14), (Dag14, Dag15), (Dag15, Dag16),
    (Dag16, Dag17), (Dag17, Dag18), (Dag18, Dag19), (Dag19, Dag20),
    (Dag20, Dag21), (Dag21, Dag22),
);
struct Dag22(Option<Box<DagCycleA>>);
fn roots(guard: Guard<'_, ()>, first: Dag0, second: Dag0) {
    drop(first);
    drop(second);
    drop(guard);
}
fn main() {}
