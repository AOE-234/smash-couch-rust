//! A display link belongs to the player only. The UI samples a coalesced
//! flag so an inactive or paused program never accumulates refresh messages.
use super::Desktop;
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send, rc::Retained, sel};
use objc2_foundation::{NSDefaultRunLoopMode, NSObject, NSObjectProtocol, NSRunLoop};
use objc2_quartz_core::CADisplayLink;
use std::cell::Cell;

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind=MainThreadOnly]
    #[ivars=Cell<bool>]
    #[name="CouchMonitorRefresh"]
    struct Monitor;
    unsafe impl NSObjectProtocol for Monitor{}
    impl Monitor{
        #[unsafe(method(couchRefresh:))]
        fn refresh(&self,_link:&CADisplayLink){self.ivars().set(true);}
    }
);

pub struct Refresh {
    monitor: Retained<Monitor>,
    link: Retained<CADisplayLink>,
}

impl Refresh {
    pub fn new(d: &Desktop) -> Self {
        let obj = Monitor::alloc(d.main).set_ivars(Cell::new(false));
        // SAFETY: The selector signature appears above. The mark is accessed
        // only from the main run loop, and both objects outlive the callback.
        unsafe {
            let monitor: Retained<Monitor> = msg_send![super(obj), init];
            let link = d
                .window
                .displayLinkWithTarget_selector(&monitor, sel!(couchRefresh:));
            link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSDefaultRunLoopMode);
            Self { monitor, link }
        }
    }
    pub fn take(&self) -> bool {
        self.monitor.ivars().replace(false)
    }
}
impl Drop for Refresh {
    fn drop(&mut self) {
        self.link.invalidate()
    }
}
