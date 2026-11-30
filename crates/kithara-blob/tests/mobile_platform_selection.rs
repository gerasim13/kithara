use kithara_blob::Reader;
use kithara_test_utils::kithara;

#[kithara::test(native, flash(false))]
#[case::linux(platform = linux, "linux")]
#[case::windows(platform = windows, "windows")]
fn native_blob_reader(#[case] expected_os: &str) {
    assert_eq!(std::env::consts::OS, expected_os);
    assert_eq!(Reader::new(&[1]).read_bool().ok(), Some(true));
}

#[kithara::test(native, flash(false))]
fn portable_blob_reader() {
    assert_eq!(Reader::new(&[0]).read_bool().ok(), Some(false));
}
