//! The helper process for this crate's tests. Teams ships no such program: it starts itself with
//! `hidden_desktop::HELPER_FLAG`.

fn main() {
    #[cfg(target_os = "linux")]
    hidden_desktop::run_child_for_tests();
}
