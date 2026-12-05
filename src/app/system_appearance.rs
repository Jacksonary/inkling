//! Native macOS system appearance integration.
//!
//! GPUI's `None` appearance clears the process-wide AppKit override, but the
//! effective appearance of that override can still lag for a run-loop turn.
//! Inkling therefore reads the system preference directly, installs the
//! matching concrete AppKit appearance, and listens for later theme changes.
//! The concrete value also keeps high-contrast appearances mapped to the
//! light/dark palettes this app supports.

use objc2::{class, msg_send, rc::Retained, runtime::AnyObject};
use objc2_foundation::{
    NSDistributedNotificationCenter, NSNotification, NSNotificationCenter, NSObjectProtocol,
    NSOperationQueue, NSString,
};

use std::ptr::NonNull;

use block2::RcBlock;
use gpui::WindowAppearance;

pub(super) struct SystemAppearanceObserver {
    center: Retained<NSDistributedNotificationCenter>,
    token: Retained<objc2::runtime::ProtocolObject<dyn NSObjectProtocol>>,
}

pub(super) struct AccessibilityDisplayObserver {
    center: Retained<NSNotificationCenter>,
    token: Retained<objc2::runtime::ProtocolObject<dyn NSObjectProtocol>>,
}

impl Drop for AccessibilityDisplayObserver {
    fn drop(&mut self) {
        let token: *const objc2::runtime::ProtocolObject<dyn NSObjectProtocol> = &*self.token;
        unsafe {
            let _: () = msg_send![&*self.center, removeObserver: token];
        }
    }
}

impl Drop for SystemAppearanceObserver {
    fn drop(&mut self) {
        let token: *const objc2::runtime::ProtocolObject<dyn NSObjectProtocol> = &*self.token;
        unsafe {
            let _: () = msg_send![&*self.center, removeObserver: token];
        }
    }
}

/// Read the system theme without consulting `NSApplication.appearance`, which
/// may contain Inkling's manual light/dark override.
fn system_is_dark() -> Option<bool> {
    unsafe {
        let defaults: *mut AnyObject = msg_send![class!(NSUserDefaults), standardUserDefaults];
        if defaults.is_null() {
            return None;
        }
        let key = NSString::from_str("AppleInterfaceStyle");
        let value: Option<Retained<NSString>> = msg_send![defaults, stringForKey: &*key];
        Some(value.is_some_and(|style| style.to_string().eq_ignore_ascii_case("dark")))
    }
}

/// Read macOS Increase Contrast independently from light/dark appearance.
pub(super) fn system_high_contrast() -> Option<bool> {
    unsafe {
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        if workspace.is_null() {
            return None;
        }
        Some(msg_send![
            workspace,
            accessibilityDisplayShouldIncreaseContrast
        ])
    }
}

/// Apply the current system light/dark mode as a concrete AppKit appearance.
/// Inkling resolves Increase Contrast into its own independent palette, so the
/// regular Aqua/Dark Aqua appearance remains the correct AppKit base.
pub(super) fn apply_system_appearance() -> Option<WindowAppearance> {
    let dark = system_is_dark()?;
    let name = if dark {
        "NSAppearanceNameDarkAqua"
    } else {
        "NSAppearanceNameAqua"
    };
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        if app.is_null() {
            return None;
        }
        let name = NSString::from_str(name);
        let appearance: *mut AnyObject = msg_send![class!(NSAppearance), appearanceNamed: &*name];
        if appearance.is_null() {
            return None;
        }
        let _: () = msg_send![app, setAppearance: appearance];
    }
    Some(if dark {
        WindowAppearance::Dark
    } else {
        WindowAppearance::Light
    })
}

/// Observe the system-wide appearance change posted when macOS switches
/// between light and dark mode.
pub(super) fn observe_system_appearance(handler: impl Fn() + 'static) -> SystemAppearanceObserver {
    let notification_name = NSString::from_str("AppleInterfaceThemeChangedNotification");
    let block = RcBlock::new(move |_notification: NonNull<NSNotification>| handler());
    let center = NSDistributedNotificationCenter::defaultCenter();
    let queue = NSOperationQueue::mainQueue();
    let token = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(&notification_name),
            None,
            Some(&queue),
            &block,
        )
    };
    SystemAppearanceObserver { center, token }
}

/// Observe the macOS accessibility display options notification. Increase
/// Contrast changes must repaint independent high-contrast semantics without
/// waiting for a light/dark switch.
pub(super) fn observe_accessibility_display_options(
    handler: impl Fn() + 'static,
) -> AccessibilityDisplayObserver {
    let notification_name =
        NSString::from_str("NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification");
    let block = RcBlock::new(move |_notification: NonNull<NSNotification>| handler());
    let queue = NSOperationQueue::mainQueue();
    let token = unsafe {
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        let center: Retained<NSNotificationCenter> = msg_send![workspace, notificationCenter];
        center.addObserverForName_object_queue_usingBlock(
            Some(&notification_name),
            None,
            Some(&queue),
            &block,
        )
    };
    let workspace: *mut AnyObject = unsafe { msg_send![class!(NSWorkspace), sharedWorkspace] };
    let center = unsafe { msg_send![workspace, notificationCenter] };
    AccessibilityDisplayObserver { center, token }
}
