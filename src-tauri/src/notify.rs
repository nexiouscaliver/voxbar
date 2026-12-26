//! macOS notifications through UNUserNotificationCenter, so they come from
//! VoxBar itself: its name and icon, its entry in System Settings, and
//! buttons. (The tauri plugin still posts through NSUserNotification, long
//! deprecated, under a borrowed identity.)

use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread};
use objc2_foundation::{NSArray, NSBundle, NSDictionary, NSError, NSSet, NSString};
use objc2_user_notifications::{
    UNMutableNotificationContent, UNNotification, UNNotificationAction,
    UNNotificationActionOptions, UNNotificationCategory, UNNotificationCategoryOptions,
    UNNotificationDefaultActionIdentifier, UNNotificationPresentationOptions,
    UNNotificationRequest, UNNotificationResponse, UNNotificationSound, UNUserNotificationCenter,
    UNUserNotificationCenterDelegate,
};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

/// What the user did with a notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activation {
    /// The button's id, or `None` for a click on the notification itself.
    pub action: Option<String>,
    pub code: String,
    pub target: String,
}

pub struct Button {
    pub id: &'static str,
    pub title: String,
}

#[derive(Default)]
pub struct Notice {
    pub title: String,
    pub body: String,
    /// Handed back in the [`Activation`].
    pub code: String,
    pub target: String,
    pub buttons: Vec<Button>,
    /// Replaces an earlier notification with the same id.
    pub id: Option<String>,
}

type Handler = Box<dyn Fn(Activation) + Send + Sync>;
static HANDLER: OnceLock<Handler> = OnceLock::new();

define_class!(
    // SAFETY: NSObject has no subclassing requirements and this type holds
    // no state.
    #[unsafe(super(NSObject))]
    #[name = "VoxBarNotificationDelegate"]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl UNUserNotificationCenterDelegate for Delegate {
        /// Show them while a VoxBar window is in front too.
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self,
            _center: &UNUserNotificationCenter,
            _notification: &UNNotification,
            done: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            done.call((UNNotificationPresentationOptions::Banner
                | UNNotificationPresentationOptions::List
                | UNNotificationPresentationOptions::Sound,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(
            &self,
            _center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            done: &block2::DynBlock<dyn Fn()>,
        ) {
            let content = response.notification().request().content();
            let info = content.userInfo();
            let text = |key: &str| {
                info.objectForKey(&NSString::from_str(key))
                    .and_then(|value| value.downcast::<NSString>().ok())
                    .map(|value| value.to_string())
                    .unwrap_or_default()
            };
            let action = response.actionIdentifier();
            // SAFETY: an immutable string constant of the framework.
            let clicked = unsafe { UNNotificationDefaultActionIdentifier };
            let activation = Activation {
                action: (!action.isEqualToString(clicked)).then(|| action.to_string()),
                code: text("code"),
                target: text("target"),
            };
            if let Some(handler) = HANDLER.get() {
                handler(activation);
            }
            done.call(());
        }
    }
);

/// The notification center refuses, by throwing, a process without a bundle:
/// `cargo test` and the bare dev binary.
fn center() -> Option<Retained<UNUserNotificationCenter>> {
    NSBundle::mainBundle().bundleIdentifier()?;
    Some(UNUserNotificationCenter::currentNotificationCenter())
}

/// Hear what the user does with notifications. Call once, at launch: a click
/// can be what launched the app.
pub fn listen(handler: impl Fn(Activation) + Send + Sync + 'static) {
    let Some(center) = center() else { return };
    if HANDLER.set(Box::new(handler)).is_err() {
        return;
    }
    // SAFETY: plain NSObject init.
    let delegate: Retained<Delegate> = unsafe { msg_send![Delegate::alloc(), init] };
    center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    // The center holds it weakly; it lives as long as the app.
    std::mem::forget(delegate);
}

/// Hand a notification to macOS. Waits, briefly, for it to be accepted.
pub fn send(notice: Notice) -> Result<(), String> {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let center = center().ok_or("notifications need the VoxBar app bundle")?;
    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str(&notice.title));
    content.setBody(&NSString::from_str(&notice.body));
    content.setSound(Some(&UNNotificationSound::defaultSound()));
    let keys = [NSString::from_str("code"), NSString::from_str("target")];
    let values = [
        NSString::from_str(&notice.code),
        NSString::from_str(&notice.target),
    ];
    let info = NSDictionary::from_slices(&[&*keys[0], &*keys[1]], &[&*values[0], &*values[1]]);
    // SAFETY: strings are property-list values, as userInfo requires.
    unsafe { content.setUserInfo(info.cast_unchecked()) };
    if !notice.buttons.is_empty() {
        let actions: Vec<_> = notice
            .buttons
            .iter()
            .map(|button| {
                UNNotificationAction::actionWithIdentifier_title_options(
                    &NSString::from_str(button.id),
                    &NSString::from_str(&button.title),
                    UNNotificationActionOptions::empty(),
                )
            })
            .collect();
        let name = NSString::from_str(&notice.code);
        let category =
            UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
                &name,
                &NSArray::from_retained_slice(&actions),
                &NSArray::new(),
                UNNotificationCategoryOptions::empty(),
            );
        // Only the meeting reminder has buttons, so this replaces nothing.
        center.setNotificationCategories(&NSSet::from_retained_slice(&[category]));
        content.setCategoryIdentifier(&name);
    }
    let id = notice
        .id
        .unwrap_or_else(|| format!("notice-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
        &NSString::from_str(&id),
        &content,
        None,
    );
    let (accepted, reply) = std::sync::mpsc::channel();
    let done = block2::RcBlock::new(move |error: *mut NSError| {
        // SAFETY: null, or valid for the length of this call.
        let error = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
        let _ = accepted.send(error);
    });
    center.addNotificationRequest_withCompletionHandler(&request, Some(&done));
    match reply.recv_timeout(Duration::from_secs(2)) {
        Ok(None) => Ok(()),
        Ok(Some(error)) => Err(error),
        Err(_) => Err("macOS did not answer".into()),
    }
}

/// Take a notification back, shown or not.
pub fn withdraw(id: &str) {
    if let Some(center) = center() {
        let ids = NSArray::from_retained_slice(&[NSString::from_str(id)]);
        center.removeDeliveredNotificationsWithIdentifiers(&ids);
    }
}
