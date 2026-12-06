use octara::{
    prelude::*,
    runtime::{TaskCx, task::Sender},
};
use octara_kit::{button, text_field};
use octoii_core::ApprovalRequest;
use octoii_ui::{
    WindowMount,
    approval::{HostSecuritySurface, begin_security_surface, dismiss_security_surface},
    chrome::set_script_diagnostic,
};

use super::{Approval, Mounted, Origin, Request, confirm, hex};

pub(super) fn select(
    display: &WindowMount,
    w: &mut WriteCx<'_>,
    mounted: Mounted,
    requests: Sender<Request>,
) {
    let callback_display = display.clone();
    let surface = HostSecuritySurface::new(move |b| {
        let locator = b.signal(String::new());
        let input = text_field(locator.into()).build();
        let display = callback_display.clone();
        let requests = requests.clone();
        vstack()
            .child(text("Enter the Agent script approval ticket").font(Font::Headline))
            .child(input)
            .child(
                button("Review")
                    .on_tap(move |w| {
                        let locator = w.get(locator).trim().to_owned();
                        if !valid_locator(&locator) {
                            set_script_diagnostic(
                                &display,
                                w,
                                mounted.window,
                                Some("Use the full Session/ticket ID".into()),
                            );
                            return;
                        }
                        dismiss_security_surface(&display, w, mounted.window);
                        let Some(revision) = w.get(mounted.revision).checked_add(1) else {
                            return;
                        };
                        w.set(mounted.revision, revision);
                        if requests
                            .send(Request::ReviewTicket {
                                locator: locator.to_ascii_lowercase(),
                                revision,
                            })
                            .is_err()
                        {
                            set_script_diagnostic(
                                &display,
                                w,
                                mounted.window,
                                Some("Script approval is unavailable".into()),
                            );
                        }
                    })
                    .build(),
            )
    });
    if !begin_security_surface(display, w, mounted.window, surface) {
        busy(display, w, mounted);
    }
}

pub(super) async fn review(
    task: &TaskCx,
    mounted: Mounted,
    display: &WindowMount,
    origin: Origin,
    requests: Sender<Request>,
    locator: String,
    revision: u64,
) {
    let result = task
        .background({
            let locator = locator.clone();
            move || fetch(&origin, &locator)
        })
        .await;
    let _ = task.write(|w| {
        if w.get(mounted.revision) != revision {
            return;
        }
        let request = match result {
            Ok(request) => request,
            Err(error) => {
                set_script_diagnostic(display, w, mounted.window, Some(error));
                return;
            }
        };
        let callback_display = display.clone();
        let digest = request.ticket.review_digest();
        let surface = HostSecuritySurface::script_ticket(&request, move |w| {
            confirm(
                w,
                mounted,
                &callback_display,
                &requests,
                revision,
                Approval::Ticket {
                    locator: locator.clone(),
                    digest,
                },
            );
        });
        if begin_security_surface(display, w, mounted.window, surface) {
            set_script_diagnostic(display, w, mounted.window, None);
        } else {
            busy(display, w, mounted);
        }
    });
}

fn fetch(origin: &Origin, locator: &str) -> Result<ApprovalRequest, String> {
    let data = origin.config_call(&["review-ticket", locator])?;
    validate_review(&data, locator)
}

fn validate_review(data: &[u8], locator: &str) -> Result<ApprovalRequest, String> {
    let review: ApprovalRequest =
        serde_json::from_slice(data).map_err(|_| "Invalid script ticket review".to_string())?;
    let expected = format!("{}/{}", review.ticket.session, hex(&review.ticket.id.0));
    if expected != locator || !review.matches_ticket() {
        return Err("Script approval ticket does not match the request".into());
    }
    Ok(review)
}

fn valid_locator(locator: &str) -> bool {
    locator.split_once('/').is_some_and(|(session, ticket)| {
        [session, ticket]
            .into_iter()
            .all(|part| part.len() == 32 && part.bytes().all(|byte| byte.is_ascii_hexdigit()))
    })
}

fn busy(display: &WindowMount, w: &mut WriteCx<'_>, mounted: Mounted) {
    set_script_diagnostic(
        display,
        w,
        mounted.window,
        Some("Finish the open confirmation before reviewing scripts".into()),
    );
}

#[cfg(test)]
mod tests {
    use octoii_core::{ApprovalTicket, DispatchId, HostId, ProcId, ProcInstance, SessionId};

    use super::*;

    #[test]
    fn native_script_review_accepts_only_the_selected_canonical_ticket_and_diff() {
        let text = "--- current\n-old\n+++ proposed\n+new".to_string();
        let mut request = ApprovalRequest {
            ticket: ApprovalTicket {
                id: DispatchId([9; 16]),
                session: SessionId([8; 16]),
                volume: [7; 16],
                target: ProcInstance {
                    proc_id: ProcId([6; 16]),
                    instance_gen: 5,
                },
                approver: HostId([4; 32]),
                writer: HostId([4; 32]),
                lease_epoch: 3,
                checkout_generation: 2,
                expires_ms: 1,
                input_digest: ApprovalRequest::digest(&text),
            },
            text,
        };
        let locator = format!("{}/{}", request.ticket.session, hex(&request.ticket.id.0));
        assert!(valid_locator(&locator));
        let payload = serde_json::to_vec(&request).unwrap();
        assert_eq!(validate_review(&payload, &locator), Ok(request.clone()));
        let unrelated = format!("{}/{}", request.ticket.session, hex(&[0; 16]));
        assert!(validate_review(&payload, &unrelated).is_err());
        request.text.push_str("\n+tampered");
        assert!(validate_review(&serde_json::to_vec(&request).unwrap(), &locator).is_err());
    }
}
