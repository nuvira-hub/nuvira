//! macOS: the system notification of a new support request (queue_alert.rs),
//! through UNUserNotificationCenter, clicked to open the support queue. macOS asks
//! the person once whether NuviraHub may show notifications: when a technician is
//! first signed in to a server with the queue, not at every start of the app.
//! Kept free of Tauri so that it can be compiled for macOS on any machine.

use std::sync::{Once, OnceLock};

use block2::{Block, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject};
use objc2::{AnyThread, class, define_class, msg_send};
use objc2_foundation::NSString;

#[link(name = "UserNotifications", kind = "framework")]
unsafe extern "C" {}

/// UNAuthorizationOptionSound | UNAuthorizationOptionAlert.
const AUTHORIZATION: usize = (1 << 1) | (1 << 2);
/// UNNotificationPresentationOptionSound | List | Banner: shown also with the app
/// in front (the caller decides when to notify).
const PRESENTATION: usize = (1 << 1) | (1 << 3) | (1 << 4);

/// What a click on a notification does.
static ON_CLICK: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "NuviraQueueAlerts"]
    struct Alerts;

    impl Alerts {
        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(&self, _center: &AnyObject, _response: &AnyObject, done: &Block<dyn Fn()>) {
            if let Some(on_click) = ON_CLICK.get() {
                on_click();
            }
            done.call(());
        }

        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(&self, _center: &AnyObject, _notification: &AnyObject, done: &Block<dyn Fn(usize)>) {
            done.call((PRESENTATION,));
        }
    }
);

/// The notification center; none outside an app bundle (where macOS would throw).
fn center() -> Option<Retained<AnyObject>> {
    let bundle: Option<Retained<AnyObject>> = unsafe { msg_send![class!(NSBundle), mainBundle] };
    let id: Option<Retained<NSString>> = bundle.and_then(|b| unsafe { msg_send![&*b, bundleIdentifier] });
    id?;
    unsafe { msg_send![class!(UNUserNotificationCenter), currentNotificationCenter] }
}

/// Sets what a click does and asks, once, for the permission to notify.
pub(crate) fn prepare(on_click: impl Fn() + Send + Sync + 'static) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = ON_CLICK.set(Box::new(on_click));
        let Some(center) = center() else {
            tracing::warn!("system notifications: not an app bundle");
            return;
        };
        let alerts: Retained<Alerts> = unsafe { msg_send![Alerts::alloc(), init] };
        let _: () = unsafe { msg_send![&*center, setDelegate: &*alerts] };
        // The center keeps its delegate weakly: this one lives as long as the app.
        std::mem::forget(alerts);
        let answered = RcBlock::new(|granted: Bool, _error: *mut AnyObject| {
            tracing::info!(granted = granted.as_bool(), "system notifications: the person's answer");
        });
        let _: () = unsafe {
            msg_send![&*center, requestAuthorizationWithOptions: AUTHORIZATION, completionHandler: &*answered]
        };
    });
}

pub(crate) fn show(title: &str, body: &str) {
    let Some(center) = center() else { return };
    unsafe {
        let content: Retained<AnyObject> = msg_send![class!(UNMutableNotificationContent), new];
        let _: () = msg_send![&*content, setTitle: &*NSString::from_str(title)];
        let _: () = msg_send![&*content, setBody: &*NSString::from_str(body)];
        let sound: Retained<AnyObject> = msg_send![class!(UNNotificationSound), defaultSound];
        let _: () = msg_send![&*content, setSound: &*sound];
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let id = NSString::from_str(&format!("support-request-{}", nanos.as_nanos()));
        let request: Retained<AnyObject> = msg_send![
            class!(UNNotificationRequest),
            requestWithIdentifier: &*id,
            content: &*content,
            trigger: std::ptr::null::<AnyObject>()
        ];
        let _: () = msg_send![
            &*center,
            addNotificationRequest: &*request,
            withCompletionHandler: std::ptr::null::<AnyObject>()
        ];
    }
}
