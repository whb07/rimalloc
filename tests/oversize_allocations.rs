use core::alloc::Layout;

use rimalloc::{Config, Rimalloc};

struct ShowErrorsGuard(bool);

impl ShowErrorsGuard {
    fn disabled() -> Self {
        let previous = Config::show_errors();
        Config::set_show_errors(false);
        Self(previous)
    }
}

impl Drop for ShowErrorsGuard {
    fn drop(&mut self) {
        Config::set_show_errors(self.0);
    }
}

#[test]
fn max_alloc_size_minus_one_returns_err_without_abort() {
    let _quiet_expected_error = ShowErrorsGuard::disabled();
    let layout = Layout::from_size_align(isize::MAX as usize - 1, 1).expect("valid layout");
    assert!(Rimalloc.allocate(layout).is_err());
}
