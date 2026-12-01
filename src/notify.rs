//! Telling the user something happened that they should know about now (security events): a
//! system notification, or for the important ones a dialog they can't miss.

/// A notification (macOS Notification Centre; Windows: a message box). Also logged.
pub fn notify(title: &str, body: &str) {
    println!("[theames] notify: {title}: {body}");
    #[cfg(target_os = "macos")]
    mac::notify(title, body);
    #[cfg(windows)]
    {
        let text = format!("{title}\n\n{body}");
        std::thread::spawn(move || crate::winshell::message(&text));
    }
}

/// A dialog with an OK button, for what mustn't be missed even with notifications turned off.
/// Doesn't wait for the answer.
pub fn alert(title: &str, body: &str) {
    println!("[theames] alert: {title}: {body}");
    #[cfg(target_os = "macos")]
    {
        if !crate::dock::in_bundle() {
            return;
        }
        let (title, body) = (title.to_string(), body.to_string());
        dispatch2::DispatchQueue::main().exec_async(move || {
            if let Some(mtm) = objc2::MainThreadMarker::new() {
                crate::onboarding::notice(mtm, &title, &body);
            }
        });
    }
    #[cfg(windows)]
    {
        let text = format!("{title}\n\n{body}");
        std::thread::spawn(move || crate::winshell::message(&text));
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_foundation::{NSError, NSString};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationRequest, UNNotificationSound, UNUserNotificationCenter,
    };
    use std::sync::Once;

    static ASKED: Once = Once::new();

    pub fn notify(title: &str, body: &str) {
        // Notification Centre only works for an app bundle (a development build just logs)
        if !crate::dock::in_bundle() {
            return;
        }
        let center = UNUserNotificationCenter::currentNotificationCenter();
        ASKED.call_once(|| {
            // macOS asks the user once whether Theames may show notifications
            let done = RcBlock::new(|granted: Bool, _err: *mut NSError| {
                if !granted.as_bool() {
                    eprintln!("[theames] notifications aren't allowed for Theames; security events still show a dialog when Teams is closed for good");
                }
            });
            center.requestAuthorizationWithOptions_completionHandler(UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound, &done);
        });
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(title));
        content.setBody(&NSString::from_str(body));
        content.setSound(Some(&UNNotificationSound::defaultSound()));
        let id = format!("theames-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(&NSString::from_str(&id), &content, None);
        center.addNotificationRequest_withCompletionHandler(&request, None);
    }
}
