use std::sync::Mutex;

use block2::{DynBlock, RcBlock};
use objc2::{
    extern_class, extern_methods,
    rc::{Retained, autoreleasepool},
    runtime::Bool,
};
use objc2_foundation::{NSError, NSObject, NSString};
use octoii_client::ipc::ApprovalPresenceError;
use tokio::sync::oneshot;

#[link(name = "LocalAuthentication", kind = "framework")]
unsafe extern "C" {}

const DEVICE_OWNER_AUTHENTICATION_WITH_BIOMETRICS: isize = 1;

extern_class!(
    // SAFETY: LocalAuthentication declares LAContext as an NSObject subclass.
    #[unsafe(super(NSObject))]
    struct LAContext;
);

impl LAContext {
    extern_methods!(
        #[unsafe(method(new))]
        #[unsafe(method_family = new)]
        fn new() -> Retained<Self>;

        #[unsafe(method(canEvaluatePolicy:error:_))]
        #[unsafe(method_family = none)]
        fn can_evaluate(&self, policy: isize) -> Result<(), Retained<NSError>>;

        #[unsafe(method(setLocalizedFallbackTitle:))]
        #[unsafe(method_family = none)]
        fn set_fallback_title(&self, title: &NSString);

        #[unsafe(method(setTouchIDAuthenticationAllowableReuseDuration:))]
        #[unsafe(method_family = none)]
        fn set_reuse_duration(&self, seconds: f64);

        #[unsafe(method(evaluatePolicy:localizedReason:reply:))]
        #[unsafe(method_family = none)]
        fn evaluate(
            &self,
            policy: isize,
            reason: &NSString,
            completion: &DynBlock<dyn Fn(Bool, *mut NSError)>,
        );

        #[unsafe(method(invalidate))]
        #[unsafe(method_family = none)]
        fn invalidate(&self);
    );
}

struct Evaluation(Retained<LAContext>);

impl Drop for Evaluation {
    fn drop(&mut self) {
        self.0.invalidate();
    }
}

pub(super) async fn verify(reason: &str) -> Result<(), ApprovalPresenceError> {
    let (sender, receiver) = oneshot::channel();
    let sender = Mutex::new(Some(sender));
    let _evaluation = autoreleasepool(|_| {
        let evaluation = Evaluation(LAContext::new());
        evaluation
            .0
            .can_evaluate(DEVICE_OWNER_AUTHENTICATION_WITH_BIOMETRICS)
            .map_err(|_| ApprovalPresenceError::Unavailable)?;
        evaluation.0.set_fallback_title(&NSString::from_str(""));
        evaluation.0.set_reuse_duration(0.0);
        let callback = RcBlock::new(move |verified: Bool, error: *mut NSError| {
            let result = if verified.as_bool() && error.is_null() {
                Ok(())
            } else {
                // SAFETY: The LocalAuthentication callback supplies nil or a live NSError.
                Err(authentication_error(unsafe { error.as_ref() }))
            };
            if let Ok(mut sender) = sender.lock()
                && let Some(sender) = sender.take()
            {
                let _ = sender.send(result);
            }
        });
        evaluation.0.evaluate(
            DEVICE_OWNER_AUTHENTICATION_WITH_BIOMETRICS,
            &NSString::from_str(reason),
            &callback,
        );
        Ok::<_, ApprovalPresenceError>(evaluation)
    })?;
    receiver
        .await
        .unwrap_or(Err(ApprovalPresenceError::Cancelled))
}

fn authentication_error(error: Option<&NSError>) -> ApprovalPresenceError {
    // LAError codes from LocalAuthentication.
    match error.map(NSError::code) {
        Some(-2 | -3 | -4 | -9) => ApprovalPresenceError::Cancelled,
        Some(-5 | -6 | -7 | -8 | -12 | -13 | -1004) => ApprovalPresenceError::Unavailable,
        _ => ApprovalPresenceError::Rejected,
    }
}
