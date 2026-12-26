// negative control for check-os-agnostic.mjs: std::os::windows behind cfg(windows) must pass
#[cfg(windows)]
pub fn f(o: &mut std::fs::OpenOptions) {
    use std::os::windows::fs::OpenOptionsExt;
    o.share_mode(1);
}

#[cfg(not(windows))]
pub fn f(_o: &mut std::fs::OpenOptions) {}
