/// Prepare hang diagnostics before a test enters checked work.
pub(crate) fn prepare_test() {
    super::install_panic_dump();
    let _watchdog_timeout = super::default_timeout();
}
