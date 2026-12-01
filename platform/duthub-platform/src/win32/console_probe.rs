//! Windows console visibility probe used by native background-tool tests.

use windows::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;

pub(crate) fn is_hidden_and_detached() -> bool {
    let mut processes = [0u32; 2];
    // SAFETY: `GetConsoleWindow` has no preconditions; `IsWindowVisible` is only
    // called when the window handle is non-null; `processes` is a valid writable
    // buffer whose exact length is passed to `GetConsoleProcessList`.
    unsafe {
        let window = GetConsoleWindow();
        let hidden = window.0.is_null() || !IsWindowVisible(window).as_bool();
        let count = GetConsoleProcessList(&mut processes);
        hidden && count <= 1
    }
}
