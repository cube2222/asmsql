//! Waits while a Mac is too hot to run at its full speed. A MacBook Air has no fan, and a benchmark of all engines takes hours.

use std::{thread::sleep, time::Duration};

/// How long to let it cool down further once macOS doesn't slow it down anymore. Otherwise, that would start again right away.
const FURTHER: Duration = Duration::from_secs(15);

/// A short pause, and a longer one if it's too hot. All engines get the same.
pub fn cool_down() {
    if !cfg!(target_os = "macos") {
        return;
    }
    sleep(Duration::from_millis(300));
    if is_hot() {
        while is_hot() {
            sleep(Duration::from_secs(1));
        }
        sleep(FURTHER);
    }
}

/// Whether macOS slows down the CPU because of its temperature. Always false elsewhere.
#[cfg(target_os = "macos")]
pub fn is_hot() -> bool {
    use std::sync::LazyLock;
    unsafe extern "C" {
        fn notify_register_check(name: *const libc::c_char, token: *mut libc::c_int) -> u32;
        fn notify_get_state(token: libc::c_int, state: *mut u64) -> u32;
    }
    static TOKEN: LazyLock<libc::c_int> = LazyLock::new(|| {
        let mut token = 0;
        assert_eq!(unsafe { notify_register_check(c"com.apple.system.thermalpressurelevel".as_ptr(), &mut token) }, 0);
        token
    });
    let mut level = 0;
    assert_eq!(unsafe { notify_get_state(*TOKEN, &mut level) }, 0);
    level > 0
}

#[cfg(not(target_os = "macos"))]
pub fn is_hot() -> bool {
    false
}
