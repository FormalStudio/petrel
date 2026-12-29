use std::cell::Cell;
use std::thread;
use std::time::Duration;

use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration};
use objc2_core_graphics::{CGDisplayBounds, CGError, CGGetActiveDisplayList};
use objc2_foundation::NSString;
use petrel_proto::Millis;

use super::system::System;
use crate::driver::mac::{self, AccessibilityElement, Clock};
use crate::driver::system::{Element, Rect};

const FIND_MY: &str = "com.apple.findmy";
/// How much of the window stays in view at the edge. macOS does not let all of it go.
const STRIP: f64 = 8.0;
/// Between two looks at whether it started or ended.
const MOMENT: Duration = Duration::from_millis(10);

pub struct ThisMac {
    clock: Clock,
    /// Where the window was before it was moved.
    place: Cell<Option<(f64, f64)>>,
}

impl ThisMac {
    pub fn new() -> Self {
        Self { clock: Clock::new(), place: Cell::default() }
    }

    fn window(&self) -> Option<AccessibilityElement> {
        self.app()?.elements("AXWindows").ok()?.into_iter().next()
    }

    fn until(&self, limit: Duration, done: impl Fn() -> bool) -> bool {
        let end = self.now() + limit;
        while !autoreleasepool(|_| done()) {
            if self.now() >= end {
                return false;
            }
            thread::sleep(MOMENT);
        }
        true
    }
}

fn pid() -> Option<libc::pid_t> {
    autoreleasepool(|_| mac::pid(FIND_MY))
}

/// The display that is the furthest to the right.
fn last_display() -> Option<Rect> {
    let (mut displays, mut count) = ([0; 16], 0);
    // SAFETY: there is room for as many as are asked for.
    let error = unsafe { CGGetActiveDisplayList(16, displays.as_mut_ptr(), &raw mut count) };
    let frames = displays.iter().take(if error == CGError::Success { count as usize } else { 0 }).map(|display| {
        let frame = CGDisplayBounds(*display);
        Rect { x: frame.origin.x, y: frame.origin.y, width: frame.size.width, height: frame.size.height }
    });
    frames.max_by(|a, b| (a.x + a.width).total_cmp(&(b.x + b.width)))
}

impl System for ThisMac {
    type Element = AccessibilityElement;

    fn allowed(&self) -> bool {
        mac::allowed(FIND_MY)
    }

    fn permission_list(&self) -> &'static str {
        mac::permission_list()
    }

    fn in_english(&self) -> bool {
        mac::in_english(FIND_MY)
    }

    fn app(&self) -> Option<AccessibilityElement> {
        Some(AccessibilityElement::app(pid()?, self.clock.clone()))
    }

    fn is_in_front(&self) -> bool {
        pid().is_some_and(|pid| mac::front_pid() == Some(pid))
    }

    fn start(&self, aside: bool) {
        autoreleasepool(|_| {
            let workspace = NSWorkspace::sharedWorkspace();
            let Some(app) = workspace.URLForApplicationWithBundleIdentifier(&NSString::from_str(FIND_MY)) else {
                return;
            };
            let quietly = NSWorkspaceOpenConfiguration::configuration();
            quietly.setActivates(false);
            quietly.setAddsToRecentItems(false);
            workspace.openApplicationAtURL_configuration_completionHandler(&app, &quietly, None);
        });
        self.place.take();
        if !self.until(Duration::from_secs(20), || self.window().is_some()) || !aside {
            return;
        }
        let (Some(window), Some(display)) = (self.window(), last_display()) else { return };
        self.place.set(window.frame().ok().map(|frame| (frame.x, frame.y)));
        window.move_to(display.x + display.width - STRIP, display.y + display.height - STRIP);
    }

    fn is_aside(&self) -> bool {
        let frame = self.window().and_then(|window| window.frame().ok());
        frame.zip(last_display()).is_some_and(|(frame, display)| frame.x >= display.x + display.width - 2.0 * STRIP)
    }

    fn bring_back(&self) {
        // One that was moved by an earlier Petrel, whose place is not known, comes to the corner of the first display.
        let (x, y) = self.place.take().unwrap_or((60.0, 60.0));
        if let Some(window) = self.window() {
            window.move_to(x, y);
        }
    }

    fn quit(&self) {
        let Some(pid) = pid() else { return };
        autoreleasepool(|_| {
            if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
                app.terminate();
            }
        });
        // SAFETY: signal 0 only asks whether there is such a process.
        self.until(Duration::from_secs(5), || unsafe { libc::kill(pid, 0) } != 0);
    }

    fn date(&self) -> Millis {
        crate::journal::now()
    }

    fn now(&self) -> Duration {
        self.clock.now()
    }

    fn sleep(&self, time: Duration) {
        thread::sleep(time);
    }

    fn stop_at(&self, time: Duration) {
        self.clock.stop_at(time);
    }
}
