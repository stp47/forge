#[derive(Default)]
pub struct Storage(pub(super) bumpalo::Bump);

impl Storage {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn reset(&mut self) {
        self.0.reset();
    }
}
