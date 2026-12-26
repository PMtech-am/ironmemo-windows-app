// positive control for check-os-agnostic.mjs: std::os::windows with no cfg(windows) gate must be rejected
use std::os::windows::fs::OpenOptionsExt;
pub fn f(o: &mut std::fs::OpenOptions) {
    o.share_mode(1);
}
