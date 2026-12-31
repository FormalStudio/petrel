//! The Mac the driver works on, through the Accessibility API.

use std::cell::Cell;
use std::ffi::c_void;
use std::fs::File;
use std::mem::MaybeUninit;
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use objc2::rc::autoreleasepool;
use objc2_app_kit::{
    NSApplicationActivationOptions, NSEvent, NSEventModifierFlags, NSEventType, NSRunningApplication, NSWorkspace,
    NSWorkspaceOpenConfiguration,
};
#[allow(deprecated)]
use objc2_application_services::{
    AXError, AXIsProcessTrustedWithOptions, AXUIElement, AXValue, AXValueType, GetFrontProcess, GetProcessPID,
};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFPreferencesAppSynchronize, CFPreferencesCopyAppValue, CFRetained,
    CFString, CFType, CGPoint, CGRect, ConcreteType,
};
use objc2_core_graphics::{
    CGDisplayBounds, CGEvent, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventType, CGMainDisplayID,
    CGSessionCopyCurrentDictionary,
};
use objc2_foundation::{
    NSArray, NSDate, NSDateFormatter, NSDateFormatterStyle, NSProcessInfo, NSString, NSTimeZone, NSURL,
};

use super::system::{Element, Key, NoDiskAccess, NotifyButton, Read, Rect, System, Unreadable};

const MESSAGES: &str = "com.apple.MobileSMS";
/// Messages answers in a few milliseconds, or is stuck.
const ANSWER: f32 = 1.0;
/// Between two looks at what is in front.
const MOMENT: Duration = Duration::from_millis(20);

#[derive(Clone)]
pub struct Clock {
    start: Instant,
    stop: Rc<Cell<Duration>>,
}

impl Clock {
    pub fn new() -> Self {
        // SAFETY: no pointers are passed. On this element the time counts for all of them.
        unsafe { AXUIElement::new_system_wide().set_messaging_timeout(ANSWER) };
        Self { start: Instant::now(), stop: Rc::new(Cell::new(Duration::MAX)) }
    }

    pub fn now(&self) -> Duration {
        self.start.elapsed()
    }

    pub fn stop_at(&self, time: Duration) {
        self.stop.set(time);
    }

    fn is_over(&self) -> bool {
        self.now() >= self.stop.get()
    }
}

pub fn on_console() -> bool {
    let Some(session) = CGSessionCopyCurrentDictionary() else { return false };
    // SAFETY: the keys are texts.
    let session = unsafe { CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(session) };
    session.get(&CFString::from_str("kCGSSessionOnConsoleKey")).is_some_and(|value| is_true(&value) == Some(true))
}

#[derive(Clone)]
pub struct AccessibilityElement {
    element: CFRetained<AXUIElement>,
    clock: Clock,
    /// Another process can draw a part of the window, such as the poster of a contact. The permission to
    /// control Messages does not hold for that part, which then counts as empty. The app itself never does.
    is_app: bool,
}

impl PartialEq for AccessibilityElement {
    fn eq(&self, other: &Self) -> bool {
        self.element == other.element
    }
}

impl AccessibilityElement {
    pub fn app(pid: libc::pid_t, clock: Clock) -> Self {
        // SAFETY: no pointers are passed.
        Self { element: unsafe { AXUIElement::new_application(pid) }, clock, is_app: true }
    }

    pub fn move_to(&self, x: f64, y: f64) -> bool {
        let mut place = CGPoint { x, y };
        // SAFETY: the pointer is to the type that is named, and a point is what a position is.
        !self.clock.is_over()
            && unsafe {
                AXValue::new(AXValueType::CGPoint, NonNull::from(&mut place).cast::<c_void>()).is_some_and(|place| {
                    self.element.set_attribute_value(&CFString::from_str("AXPosition"), &place) == AXError::Success
                })
            }
    }

    fn read(&self, attribute: &str) -> Read<Option<CFRetained<CFType>>> {
        if self.clock.is_over() {
            return Err(Unreadable);
        }
        let mut value: *const CFType = ptr::null();
        // SAFETY: the pointer is valid, and what is written there is ours to release.
        let (error, value) = unsafe {
            let error = self.element.copy_attribute_value(&CFString::from_str(attribute), NonNull::from(&mut value));
            (error, NonNull::new(value.cast_mut()).map(|value| CFRetained::from_raw(value)))
        };
        match error {
            AXError::Success => Ok(value),
            AXError::NoValue | AXError::AttributeUnsupported => Ok(None),
            AXError::APIDisabled if !self.is_app => Ok(None),
            _ => Err(Unreadable),
        }
    }
}

impl Element for AccessibilityElement {
    fn text(&self, attribute: &str) -> Read<String> {
        let value = self.read(attribute)?;
        Ok(value.and_then(|value| Some(value.downcast_ref::<CFString>()?.to_string())).unwrap_or_default())
    }

    fn flag(&self, attribute: &str) -> Read<Option<bool>> {
        Ok(self.read(attribute)?.and_then(|value| is_true(&value)))
    }

    fn elements(&self, attribute: &str) -> Read<Vec<Self>> {
        let Some(value) = self.read(attribute)? else { return Ok(vec![]) };
        let wrapped = |element| Self { element, clock: self.clock.clone(), is_app: false };
        Ok(match value.downcast::<AXUIElement>() {
            Ok(element) => vec![wrapped(element)],
            Err(value) => list::<AXUIElement>(&value).into_iter().map(wrapped).collect(),
        })
    }

    fn frame(&self) -> Read<Rect> {
        let value = self.read("AXFrame")?.ok_or(Unreadable)?;
        let mut frame = CGRect::default();
        let value = value.downcast_ref::<AXValue>().ok_or(Unreadable)?;
        // SAFETY: the pointer is to the type that is asked for.
        if !unsafe { value.value(AXValueType::CGRect, NonNull::from(&mut frame).cast::<c_void>()) } {
            return Err(Unreadable);
        }
        Ok(Rect { x: frame.origin.x, y: frame.origin.y, width: frame.size.width, height: frame.size.height })
    }

    fn actions(&self) -> Read<Vec<String>> {
        if self.clock.is_over() {
            return Err(Unreadable);
        }
        let mut names: *const CFArray = ptr::null();
        // SAFETY: the pointer is valid, and what is written there is ours to release.
        let (error, names) = unsafe {
            let error = self.element.copy_action_names(NonNull::from(&mut names));
            (error, NonNull::new(names.cast_mut()).map(|names| CFRetained::from_raw(names)))
        };
        match (error, names) {
            (AXError::Success, Some(names)) => {
                Ok(list::<CFString>(&names).iter().map(|name| name.to_string()).collect())
            }
            (AXError::Success | AXError::NoValue | AXError::ActionUnsupported, _) => Ok(vec![]),
            (AXError::APIDisabled, _) if !self.is_app => Ok(vec![]),
            _ => Err(Unreadable),
        }
    }

    fn perform(&self, action: &str) -> bool {
        // SAFETY: no pointers are passed.
        !self.clock.is_over() && unsafe { self.element.perform_action(&CFString::from_str(action)) } == AXError::Success
    }

    fn write(&self, value: &str) -> bool {
        let (attribute, value) = (CFString::from_str("AXValue"), CFString::from_str(value));
        // SAFETY: a text is what the value of a field is.
        !self.clock.is_over() && unsafe { self.element.set_attribute_value(&attribute, &value) } == AXError::Success
    }
}

/// Whatever of that type is in an array.
fn list<T: ConcreteType>(value: &CFType) -> Vec<CFRetained<T>> {
    let Some(array) = value.downcast_ref::<CFArray>() else { return vec![] };
    // SAFETY: the arrays of the Accessibility API and of preferences hold objects.
    let array = unsafe { &*ptr::from_ref(array).cast::<CFArray<CFType>>() };
    array.iter().filter_map(|value| value.downcast::<T>().ok()).collect()
}

fn is_true(value: &CFType) -> Option<bool> {
    let flag = value.downcast_ref::<CFBoolean>().map(CFBoolean::as_bool);
    flag.or_else(|| Some(value.downcast_ref::<CFNumber>()?.as_i64()? != 0))
}

pub struct ThisMac {
    messages: PathBuf,
    home: PathBuf,
    clock: Clock,
    /// When Messages was last seen in front.
    in_front: Arc<Mutex<Option<Instant>>>,
    /// Whether it was Petrel that brought it there, and what was in front until then.
    is_ours: Arc<AtomicBool>,
    behind: Cell<Option<libc::pid_t>>,
    /// Whether it got there.
    came: Cell<bool>,
}

impl ThisMac {
    pub fn new(messages: PathBuf, home: PathBuf) -> Self {
        let in_front: Arc<Mutex<Option<Instant>>> = Arc::default();
        let seen = Arc::downgrade(&in_front);
        let is_ours = Arc::new(AtomicBool::new(false));
        let ours = is_ours.clone();
        thread::spawn(move || {
            while let Some(seen) = seen.upgrade() {
                if autoreleasepool(|_| is_in_front()) && !ours.load(Ordering::Relaxed) {
                    *seen.lock().unwrap() = Some(Instant::now());
                }
                drop(seen);
                thread::sleep(Duration::from_secs(1));
            }
        });
        Self { messages, home, clock: Clock::new(), in_front, is_ours, behind: Cell::default(), came: Cell::default() }
    }
}

fn messages_pid() -> Option<libc::pid_t> {
    pid(MESSAGES)
}

pub fn pid(bundle: &str) -> Option<libc::pid_t> {
    let running = NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(bundle));
    running.firstObject().map(|app| app.processIdentifier()).filter(|pid| *pid > 0)
}

/// What NSWorkspace says is in front does not change in a program without a main run loop.
#[allow(deprecated)]
pub fn front_pid() -> Option<libc::pid_t> {
    let mut process = MaybeUninit::zeroed();
    let mut pid = 0;
    // SAFETY: both pointers are valid, and zeroes are a serial number.
    let found =
        unsafe { GetFrontProcess(process.as_mut_ptr()) == 0 && GetProcessPID(process.as_ptr(), &raw mut pid) == 0 };
    found.then_some(pid)
}

fn since_any(events: &[CGEventType]) -> Duration {
    let since = |kind| {
        // The state of the hardware also counts what somebody does in another session.
        let seconds = CGEventSource::seconds_since_last_event_type(CGEventSourceStateID::CombinedSessionState, kind);
        Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX)
    };
    events.iter().copied().map(since).min().unwrap_or(Duration::MAX)
}

fn is_in_front() -> bool {
    messages_pid().is_some_and(|pid| Some(pid) == front_pid())
}

fn activate(pid: libc::pid_t) -> bool {
    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        .is_some_and(|app| app.activateWithOptions(NSApplicationActivationOptions::empty()))
}

fn preference(bundle: &str, key: &str) -> Option<CFRetained<CFType>> {
    let app = CFString::from_str(bundle);
    CFPreferencesAppSynchronize(&app);
    CFPreferencesCopyAppValue(&CFString::from_str(key), &app)
}

/// Whether macOS lets this program control that app.
pub fn allowed(bundle: &str) -> bool {
    // Since macOS 27.3 access can be to one app instead of all of them.
    // SAFETY: the symbol is a constant CFString where there is one.
    let target = unsafe {
        let target = libc::dlsym(libc::RTLD_DEFAULT, c"kAXTrustedCheckOptionTargetBundleIdentifier".as_ptr());
        target.cast::<&CFString>().as_ref()
    };
    let options = target.map(|key| CFDictionary::from_slices(&[*key], &[&*CFString::from_str(bundle)]));
    // SAFETY: the option is a text, as it has to be.
    unsafe { AXIsProcessTrustedWithOptions(options.as_ref().map(|options| options.as_opaque())) }
}

pub fn permission_list() -> &'static str {
    if objc2::available!(macos = 27.3) { "System & App Protection Override" } else { "Accessibility" }
}

pub fn in_english(bundle: &str) -> bool {
    let languages = preference(bundle, "AppleLanguages").map(|value| list::<CFString>(&value)).unwrap_or_default();
    languages.first().is_some_and(|language| language.to_string().starts_with("en"))
}

impl System for ThisMac {
    type Element = AccessibilityElement;

    fn allowed(&self) -> bool {
        allowed(MESSAGES)
    }

    fn permission_list(&self) -> &'static str {
        permission_list()
    }

    fn is_running(&self) -> bool {
        autoreleasepool(|_| messages_pid().is_some())
    }

    fn in_english(&self) -> bool {
        in_english(MESSAGES)
    }

    fn messages(&self) -> Option<AccessibilityElement> {
        let pid = autoreleasepool(|_| messages_pid())?;
        Some(AccessibilityElement::app(pid, self.clock.clone()))
    }

    fn preference(&self, key: &str) -> Result<Option<String>, NoDiskAccess> {
        if let Some(value) = preference(MESSAGES, key) {
            return Ok(value.downcast_ref::<CFString>().map(|text| text.to_string()));
        }
        // Trying to open it is also what puts Petrel in the list in System Settings.
        let home = std::env::var_os("HOME").unwrap_or_default();
        let file = Path::new(&home).join(format!("Library/Preferences/{MESSAGES}.plist"));
        File::open(file).map(|_| None).map_err(|_| NoDiskAccess)
    }

    fn on_console(&self) -> bool {
        on_console()
    }

    fn since_in_front(&self) -> Duration {
        self.in_front.lock().unwrap().map_or(Duration::MAX, |seen| seen.elapsed())
    }

    fn since_input(&self) -> Duration {
        // The type that stands for any input also counts events nobody caused.
        let others =
            [CGEventType::KeyDown, CGEventType::MouseMoved, CGEventType::LeftMouseDragged, CGEventType::ScrollWheel];
        since_any(&others).min(self.since_click())
    }

    fn since_click(&self) -> Duration {
        since_any(&[CGEventType::LeftMouseDown, CGEventType::RightMouseDown, CGEventType::OtherMouseDown])
    }

    fn pointer(&self) -> (f64, f64) {
        let place = CGEvent::location(CGEvent::new(None).as_deref());
        (place.x, place.y)
    }

    fn come_forward(&self) {
        autoreleasepool(|_| {
            let Some(pid) = messages_pid() else { return };
            self.is_ours.store(true, Ordering::Relaxed);
            // No program has the number -1.
            let front = front_pid().unwrap_or(-1);
            self.behind.set((front != pid).then_some(front));
            self.came.set(false);
            activate(pid);
            let start = Instant::now();
            while !self.came.get() && start.elapsed() < Duration::from_secs(2) {
                thread::sleep(MOMENT);
                self.came.set(is_in_front());
            }
        });
    }

    fn step_back(&self) -> bool {
        let Some(behind) = self.behind.take() else {
            self.is_ours.store(false, Ordering::Relaxed);
            return false;
        };
        autoreleasepool(|_| {
            // It can still be on its way to the front.
            let start = Instant::now();
            while !self.came.get() && !is_in_front() && start.elapsed() < Duration::from_secs(1) {
                thread::sleep(MOMENT);
            }
            let finder = || {
                let finder = NSString::from_str("com.apple.finder");
                let finder = NSRunningApplication::runningApplicationsWithBundleIdentifier(&finder).firstObject();
                finder.map_or(-1, |finder| finder.processIdentifier())
            };
            for pid in [behind, finder()] {
                let start = Instant::now();
                if is_in_front() && activate(pid) {
                    while is_in_front() && start.elapsed() < Duration::from_millis(500) {
                        thread::sleep(MOMENT);
                    }
                }
            }
        });
        self.is_ours.store(false, Ordering::Relaxed);
        true
    }

    fn stay_in_front(&self) {
        self.behind.take();
        *self.in_front.lock().unwrap() = Some(Instant::now());
        self.is_ours.store(false, Ordering::Relaxed);
    }

    fn read_allowed(&self, guid: &str, through: Option<i64>) -> bool {
        let chat = crate::chatdb::ChatDb::open(&self.messages, &self.home)
            .and_then(|db| db.link_chat(super::screen::chat_identifier(guid)));
        let Ok(Some(chat)) = chat else { return false };
        super::screen::same_chat(&chat.guid, guid)
            && (chat.unread == 0 || chat.last_message.is_some_and(|last| Some(last.date) <= through))
    }

    fn can_leave_for_notify(&self, guid: &str) -> bool {
        // A previous transcript with its own button can linger after the selection changes.
        let Ok(db) = crate::chatdb::ChatDb::open(&self.messages, &self.home) else { return false };
        let Ok(Some(chat)) = db.link_chat(super::screen::chat_identifier(guid)) else { return false };
        super::screen::same_chat(&chat.guid, guid)
            && chat.unread == 0
            && matches!(db.pending_notify(&chat.guid), Ok(false))
    }

    fn can_notify(&self, message: &petrel_proto::Message) -> bool {
        let chat = crate::chatdb::ChatDb::open(&self.messages, &self.home)
            .and_then(|db| db.link_chat(super::screen::chat_identifier(&message.chat)));
        let Ok(Some(chat)) = chat else { return false };
        chat.guid == message.chat
            && chat.unread == 0
            && chat.last_message.is_some_and(|last| {
                last.guid == message.guid
                    && last.from_me
                    && last.delivered_quietly
                    && !last.notified
                    && last.unsent_at.is_none()
            })
    }

    fn notify_button(&self, text: &str) -> Result<NotifyButton, &'static str> {
        let missing = "Petrel needs its bundled Notify helper";
        let exe = std::env::current_exe().map_err(|_| missing)?;
        let helper = exe.parent().and_then(Path::parent).ok_or(missing)?.join("Helpers/Notify");
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut child =
            Command::new(helper).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().map_err(|_| missing)?;
        if let Some(mut input) = child.stdin.take() {
            let _ = input.write_all(text.as_bytes());
        }
        let output = child.wait_with_output().map_err(|_| missing)?;
        match output.status.code() {
            Some(0) => serde_json::from_slice(&output.stdout).map_err(|_| "Messages returned no button"),
            Some(2) => Err("Allow Petrel to record the screen on the Mac to locate Notify Anyway"),
            Some(3) => Err("Messages does not offer Notify Anyway for this message"),
            _ => Err("Petrel could not read the Messages window"),
        }
    }

    fn click_notify(&self, button: NotifyButton) -> bool {
        autoreleasepool(|_| {
            // AppKit flips Y against the primary screen. Messages expects a window-relative point.
            let height = CGDisplayBounds(CGMainDisplayID()).size.height;
            let point = CGPoint { x: button.x, y: height - button.y };
            let event = |kind, pressure| {
                let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
                    kind, point, NSEventModifierFlags::empty(), NSProcessInfo::processInfo().systemUptime(),
                    button.window as isize, None, 1, 1, pressure,
                )?.CGEvent()?;
                let location = CGEvent::location(Some(&event));
                ((location.x - button.x).abs() < 1.0 && (location.y - button.y).abs() < 1.0).then_some(event)
            };
            let (Some(down), Some(up)) = (event(NSEventType::LeftMouseDown, 1.0), event(NSEventType::LeftMouseUp, 0.0))
            else {
                return false;
            };
            if messages_pid() != Some(button.pid) || front_pid() != Some(button.pid) || self.on_console() {
                return false;
            }
            CGEvent::post_to_pid(button.pid, Some(&down));
            CGEvent::post_to_pid(button.pid, Some(&up));
            true
        })
    }

    fn reopen(&self) {
        match std::process::Command::new("/usr/bin/open").args(["-g", "-a", "Messages"]).status() {
            Ok(status) if status.success() => {}
            Ok(status) => tracing::warn!(%status, "could not reopen Messages"),
            Err(error) => tracing::warn!(%error, "could not run open"),
        }
    }

    fn open(&self, link: &str) {
        autoreleasepool(|_| {
            let workspace = NSWorkspace::sharedWorkspace();
            let app = workspace.URLForApplicationWithBundleIdentifier(&NSString::from_str(MESSAGES));
            let (Some(link), Some(app)) = (NSURL::URLWithString(&NSString::from_str(link)), app) else { return };
            let quietly = NSWorkspaceOpenConfiguration::configuration();
            quietly.setActivates(false);
            quietly.setAddsToRecentItems(false);
            workspace.openURLs_withApplicationAtURL_configuration_completionHandler(
                &NSArray::from_retained_slice(&[link]),
                &app,
                &quietly,
                None,
            );
        });
    }

    fn press(&self, key: Key) -> bool {
        // The places on the keyboard, as HIToolbox numbers them.
        let code = match key {
            Key::Return => 0x24,
            Key::Space => 0x31,
            Key::Delete => 0x33,
            Key::Escape => 0x35,
            Key::Down => 0x7d,
            Key::Right => 0x7c,
        };
        let Some(pid) = autoreleasepool(|_| messages_pid()) else { return false };
        for down in [true, false] {
            let event = CGEvent::new_keyboard_event(None, code, down);
            // It would come with the modifiers somebody holds down at this moment.
            CGEvent::set_flags(event.as_deref(), CGEventFlags::empty());
            if autoreleasepool(|_| front_pid()) != Some(pid) {
                // The first half may have been given already.
                return !down;
            }
            CGEvent::post_to_pid(pid, event.as_deref());
        }
        true
    }

    fn time_of_day(&self, millis: i64) -> String {
        autoreleasepool(|_| {
            // The time zone is otherwise the one from when the program started.
            NSTimeZone::resetSystemTimeZone();
            let formatter = NSDateFormatter::new();
            formatter.setDateStyle(NSDateFormatterStyle::NoStyle);
            formatter.setTimeStyle(NSDateFormatterStyle::ShortStyle);
            let date = NSDate::dateWithTimeIntervalSince1970(millis as f64 / 1000.0);
            formatter.stringFromDate(&date).to_string()
        })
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
