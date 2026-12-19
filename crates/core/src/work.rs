//! Work interval stubs for region encoding (no-op on Windows/non-macOS).

pub struct Work;

impl Work {
    pub fn join() -> Option<Box<Work>> {
        None
    }
    pub fn begin(self: &mut Box<Self>, _us: u64) {}
    pub fn end(&mut self) {}
}

pub fn share(_n: usize, _f: &(dyn Fn(usize) + Sync)) -> bool {
    false
}
