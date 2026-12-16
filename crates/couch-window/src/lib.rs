//! Small shared AppKit shell. One owner keeps the Cocoa event queue on the
//! main thread. Closing the window reports a request to the owning program,
//! which decides when it is safe to finish a session.
#![cfg(target_os = "macos")]
mod form;
pub use form::Form;
mod refresh;
pub use objc2::MainThreadMarker;
pub use objc2::rc::{Retained, autoreleasepool};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::*;
pub use objc2_app_kit::{NSButton, NSView, NSWindow};
use objc2_foundation::{
    NSArray, NSDate, NSDefaultRunLoopMode, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize,
    NSString, NSURL,
};
use objc2_uniform_type_identifiers::UTType;
pub use refresh::ScreenTiming;
use std::{cell::RefCell, collections::VecDeque, path::PathBuf, time::Duration};

pub const QUIT: isize = -1;
pub const RETURN: isize = -2;
pub const ESCAPE: isize = -3;
pub const INK: u32 = 0xf7f8fa;
pub const MUTED: u32 = 0xb7bfca;
pub const ACCENT: u32 = 0x59ebcd;
pub const BACKGROUND: u32 = 0x171a20;
pub const PANEL: u32 = 0x242932;

/// Only primary-button events from the foreground player's own content
/// view. Coordinates are local backing pixels measured from the top left.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pointer {
    Down([f64; 2]),
    Drag([f64; 2]),
    Up([f64; 2]),
}

type Inbox = RefCell<VecDeque<isize>>;

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars=Inbox]
    #[name="CouchDesktopControls"]
    struct Target;

    unsafe impl NSObjectProtocol for Target {}
    // Closing is an explicit event. Hiding, switching desktops or minimizing
    // the app may change visibility without asking the session to finish.
    unsafe impl NSWindowDelegate for Target {
        #[unsafe(method(windowShouldClose:))]
        #[allow(non_snake_case)]
        fn windowShouldClose(&self,_sender:&NSWindow)->bool{
            self.ivars().borrow_mut().push_back(QUIT);
            false
        }
    }
    impl Target {
        #[unsafe(method(couchPressed:))]
        fn pressed(&self, sender:&NSButton) {
            self.ivars().borrow_mut().push_back(sender.tag());
        }
        #[unsafe(method(couchQuit:))]
        fn quit(&self, _sender:&NSMenuItem) {
            self.ivars().borrow_mut().push_back(QUIT);
        }
    }
);
impl Target {
    fn new(main: MainThreadMarker) -> Retained<Self> {
        let obj = Self::alloc(main).set_ivars(Inbox::default());
        // SAFETY: Target is an NSObject subclass with initialized Rust ivars.
        unsafe { msg_send![super(obj), init] }
    }
}

fn text(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}
fn color(rgb: u32) -> Retained<NSColor> {
    let ch = |bits| ((rgb >> bits) & 255u32) as f64 / 255.;
    NSColor::colorWithSRGBRed_green_blue_alpha(ch(16), ch(8), ch(0), 1.)
}
fn frame([x, y, w, h]: [f64; 4]) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

pub struct Desktop {
    pub main: MainThreadMarker,
    app: Retained<NSApplication>,
    pub window: Retained<NSWindow>,
    target: Retained<Target>,
    height: f64,
    width: f64,
    shown: RefCell<Option<form::Shown>>,
}

impl Desktop {
    pub fn new(main: MainThreadMarker, title: &str, size: [f64; 2], resizable: bool) -> Self {
        let app = NSApplication::sharedApplication(main);
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        let target = Target::new(main);
        let bar = NSMenu::new(main);
        let first = NSMenuItem::new(main);
        let menu = NSMenu::new(main);
        // SAFETY: The action signature is defined above. Desktop owns its
        // target until the windows and the menu have been detached.
        unsafe {
            let item = menu.addItemWithTitle_action_keyEquivalent(
                &text(&format!("Quit {title}")),
                Some(sel!(couchQuit:)),
                &text("q"),
            );
            item.setTarget(Some(&target));
        }
        first.setSubmenu(Some(&menu));
        bar.addItem(&first);
        let edit = NSMenuItem::new(main);
        let submenu = NSMenu::new(main);
        submenu.setTitle(&text("Edit"));
        for (name, key, action) in [
            ("Cut", "x", sel!(cut:)),
            ("Copy", "c", sel!(copy:)),
            ("Paste", "v", sel!(paste:)),
            ("Select All", "a", sel!(selectAll:)),
        ] {
            // SAFETY: Standard responder-chain actions, handled by AppKit's field editor.
            unsafe {
                submenu.addItemWithTitle_action_keyEquivalent(
                    &text(name),
                    Some(action),
                    &text(key),
                );
            }
        }
        edit.setSubmenu(Some(&submenu));
        bar.addItem(&edit);
        app.setMainMenu(Some(&bar));
        let mut flags = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable;
        if resizable {
            flags |= NSWindowStyleMask::Resizable;
        }
        let [width, height] = size;
        // SAFETY: The retained NSWindow is released once by Rust, including
        // when the red close button is used.
        let window = unsafe {
            let w = NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(main),
                frame([0., 0., width, height]),
                flags,
                NSBackingStoreType::Buffered,
                false,
            );
            w.setReleasedWhenClosed(false);
            w
        };
        window.setBackgroundColor(Some(&color(BACKGROUND)));
        // SAFETY: Dark Aqua is available on the supported versions of macOS.
        if let Some(style) = NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua }) {
            window.setAppearance(Some(&style));
        }
        window.setTitle(&text(title));
        window.setDelegate(Some(objc2::runtime::ProtocolObject::from_ref(&*target)));
        window.center();
        app.finishLaunching();
        Self {
            main,
            app,
            window,
            target,
            height,
            width,
            shown: RefCell::new(None),
        }
    }
    pub fn show(&self) {
        if self.window.isMiniaturized() {
            self.window.deminiaturize(None);
        }
        self.window.makeKeyAndOrderFront(None);
        self.app.activate();
    }
    pub fn title(&self, title: &str) {
        self.window.setTitle(&text(title));
    }
    pub fn can_draw(&self) -> bool {
        self.window.isVisible()
            && !self.window.isMiniaturized()
            && self
                .window
                .occlusionState()
                .contains(NSWindowOcclusionState::Visible)
    }
    pub fn is_front(&self) -> bool {
        self.app.isActive() && self.window.isKeyWindow()
    }
    pub fn front_pid(&self) -> Option<u32> {
        let running = NSWorkspace::sharedWorkspace().frontmostApplication()?;
        u32::try_from(running.processIdentifier()).ok()
    }
    pub fn toggle_full_screen(&self) {
        self.window.toggleFullScreen(None);
    }
    pub fn root(&self) -> Retained<NSView> {
        NSView::initWithFrame(
            NSView::alloc(self.main),
            frame([0., 0., self.width, self.height]),
        )
    }
    pub fn attach(&self, view: &NSView) {
        self.shown.borrow_mut().take();
        self.window.setContentView(Some(view));
    }
    pub fn click(&self) -> Option<isize> {
        self.target.ivars().borrow_mut().pop_front()
    }
    /// Keep a bounded event batch. Even a flood of mouse moves should not
    /// starve controller polling, child-process cleanup or the emulated CPU.
    pub fn events(&self, wait: Duration) {
        self.pump(wait, None);
    }

    /// The launcher never uses this path. No tracking monitors are set up.
    pub fn player_events(&self, wait: Duration, view: &NSView) -> Vec<Pointer> {
        self.pump(wait, Some(view))
    }

    fn pump(&self, wait: Duration, view: Option<&NSView>) -> Vec<Pointer> {
        let mut contacts = Vec::new();
        let end = NSDate::dateWithTimeIntervalSinceNow(wait.as_secs_f64());
        let now = NSDate::date();
        for n in 0..32 {
            let until = if n == 0 { &end } else { &now };
            // SAFETY: AppKit's constant default run-loop mode is non-null.
            let mode = unsafe { NSDefaultRunLoopMode };
            let Some(e) = self.app.nextEventMatchingMask_untilDate_inMode_dequeue(
                NSEventMask::Any,
                Some(until),
                mode,
                true,
            ) else {
                break;
            };
            if e.r#type() == NSEventType::KeyDown
                && self.is_front()
                && e.modifierFlags()
                    .intersection(
                        NSEventModifierFlags::Command
                            | NSEventModifierFlags::Option
                            | NSEventModifierFlags::Control,
                    )
                    .is_empty()
            {
                let action = match e.keyCode() {
                    36 | 76 => Some(self.focused_action().unwrap_or(RETURN)),
                    53 => Some(ESCAPE),
                    _ => None,
                };
                if let Some(action) = action {
                    // A held Return must not advance through a second screen.
                    if !e.isARepeat() {
                        self.target.ivars().borrow_mut().push_back(action);
                        break;
                    }
                    continue;
                }
            }
            if let Some(view) = view
                && matches!(
                    e.r#type(),
                    NSEventType::LeftMouseDown
                        | NSEventType::LeftMouseDragged
                        | NSEventType::LeftMouseUp
                )
                && self.is_front()
                && self.can_draw()
                && e.windowNumber() == self.window.windowNumber()
                && self
                    .window
                    .contentView()
                    .is_some_and(|v| std::ptr::eq(&*v, view))
            {
                let p = view
                    .convertPointToBacking(view.convertPoint_fromView(e.locationInWindow(), None));
                let bounds = view.convertRectToBacking(view.bounds());
                let y = p.y - bounds.origin.y;
                let xy = [
                    p.x - bounds.origin.x,
                    if view.isFlipped() {
                        y
                    } else {
                        bounds.size.height - y
                    },
                ];
                match e.r#type() {
                    NSEventType::LeftMouseDown => contacts.push(Pointer::Down(xy)),
                    NSEventType::LeftMouseUp => contacts.push(Pointer::Up(xy)),
                    _ => contacts.push(Pointer::Drag(xy)),
                }
            }
            self.app.sendEvent(&e);
            if !self.target.ivars().borrow().is_empty() {
                break;
            }
        }
        self.app.updateWindows();
        contacts
    }

    fn rect(&self, [x, top, w, h]: [f64; 4]) -> NSRect {
        frame([x, self.height - top - h, w, h])
    }
    fn panel(&self, parent: &NSView, rect: [f64; 4], rgb: u32) -> Retained<NSBox> {
        let p = NSBox::initWithFrame(NSBox::alloc(self.main), self.rect(rect));
        p.setBoxType(NSBoxType::Custom);
        p.setTitlePosition(NSTitlePosition::NoTitle);
        p.setBorderWidth(0.);
        p.setCornerRadius(13.);
        p.setFillColor(&color(rgb));
        p.setAccessibilityElement(false);
        parent.addSubview(&p);
        p
    }
    pub fn label(
        &self,
        parent: &NSView,
        rect: [f64; 4],
        s: &str,
        size: f64,
        weight: f64,
        rgb: u32,
    ) -> Retained<NSTextField> {
        let t = NSTextField::wrappingLabelWithString(&text(s), self.main);
        t.setFont(Some(&NSFont::systemFontOfSize_weight(size, weight)));
        t.setTextColor(Some(&color(rgb)));
        t.setFrame(self.rect(rect));
        t.setSelectable(false);
        parent.addSubview(&t);
        t
    }
    pub fn button(
        &self,
        parent: &NSView,
        rect: [f64; 4],
        s: &str,
        tag: isize,
        primary: bool,
        enabled: bool,
    ) -> Retained<NSButton> {
        // SAFETY: Only the buttons created here send couchPressed: to the held target.
        let b = unsafe {
            NSButton::buttonWithTitle_target_action(
                &text(s),
                Some(&self.target),
                Some(sel!(couchPressed:)),
                self.main,
            )
        };
        b.setFrame(self.rect(rect));
        b.setTag(tag);
        b.setEnabled(enabled);
        if primary {
            b.setBezelColor(Some(&color(0x116f67)));
            b.setKeyEquivalent(&text("\r"));
        }
        parent.addSubview(&b);
        b
    }
    pub fn message(&self, title: &str, description: &str) {
        let alert = NSAlert::new(self.main);
        alert.setMessageText(&text(title));
        alert.setInformativeText(&text(description));
        alert.addButtonWithTitle(&text("OK"));
        alert.runModal();
    }
    pub fn confirm_open(&self) -> bool {
        let alert = NSAlert::new(self.main);
        alert.setMessageText(&text("Open this program in the player?"));
        alert.setInformativeText(&text("The file check is complete. The Rust player is unfinished. It may stop before you see a picture. Your original app and saves stay separate."));
        alert.addButtonWithTitle(&text("Stay here"));
        alert.addButtonWithTitle(&text("Open player"));
        alert.runModal() == NSAlertSecondButtonReturn
    }

    pub fn confirm_stop(&self) -> bool {
        let alert = NSAlert::new(self.main);
        alert.setMessageText(&text("Close the unresponsive player?"));
        alert.setInformativeText(&text("Anything you haven’t saved in this session may be lost. This closes only the player opened by this window."));
        alert.addButtonWithTitle(&text("Keep waiting"));
        alert.addButtonWithTitle(&text("Close player"));
        alert.runModal() == NSAlertSecondButtonReturn
    }

    pub fn rename(&self, title: &str, current: &str) -> Option<String> {
        let alert = NSAlert::new(self.main);
        alert.setMessageText(&text(title));
        alert.setInformativeText(&text("Choose a short name. It stays on this Mac."));
        let field = NSTextField::textFieldWithString(&text(current), self.main);
        field.setFrame(frame([0., 0., 275., 26.]));
        alert.setAccessoryView(Some(&field));
        alert.addButtonWithTitle(&text("Save name"));
        alert.addButtonWithTitle(&text("Cancel"));
        alert.window().setInitialFirstResponder(Some(&field));
        (alert.runModal() == NSAlertFirstButtonReturn).then(|| field.stringValue().to_string())
    }
    pub fn pick_file(&self, prompt: &str, exts: &[&str]) -> Option<PathBuf> {
        let panel = NSOpenPanel::openPanel(self.main);
        panel.setAllowsMultipleSelection(false);
        panel.setCanChooseDirectories(false);
        panel.setCanChooseFiles(true);
        panel.setResolvesAliases(false);
        panel.setMessage(Some(&text(prompt)));
        panel.setPrompt(Some(&text("Choose")));
        let types: Vec<_> = exts
            .iter()
            .filter_map(|s| UTType::typeWithFilenameExtension(&text(s)))
            .collect();
        if types.len() == exts.len() && !types.is_empty() {
            panel.setAllowedContentTypes(&NSArray::from_retained_slice(&types));
        }
        if panel.runModal() != NSModalResponseOK {
            return None;
        }
        let url = panel.URL()?;
        if !url.isFileURL() {
            return None;
        }
        Some(PathBuf::from(url.path()?.to_string()))
    }
    pub fn bluetooth_settings(&self) -> bool {
        NSURL::URLWithString(&text(
            "x-apple.systempreferences:com.apple.BluetoothSettings",
        ))
        .is_some_and(|url| NSWorkspace::sharedWorkspace().openURL(&url))
    }
}
impl Drop for Desktop {
    fn drop(&mut self) {
        self.app.setMainMenu(None);
        self.window.setContentView(None);
        self.window.setDelegate(None);
        self.window.orderOut(None);
    }
}
