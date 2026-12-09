//! Responses to a resident-owned, pending interaction.

use std::fmt;

use serde::{Deserialize, Serialize};
use zeroize::ZeroizeOnDrop;

/// A one-shot answer. Keep secret replies on the transient operator transport.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum InteractionReply {
    Text(String),
    Option(String),
    Secret(InteractionSecret),
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize, ZeroizeOnDrop)]
pub struct InteractionSecret(pub String);

impl fmt::Debug for InteractionSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        rpc::{RpcCall, RpcCredential, RpcRequest},
        syscall::Syscall,
    };

    #[test]
    fn secret_reply_crosses_the_wire_with_a_redacted_debug_representation() {
        fn zeroizes<T: ZeroizeOnDrop>() {}
        zeroizes::<InteractionSecret>();
        let call = Syscall::RespondInteraction {
            request_id: "request".into(),
            response: InteractionReply::Secret(InteractionSecret("fixture-private-value".into())),
        };
        let debug = format!("{call:?}");
        assert!(debug.contains("[redacted]"));
        assert!(!debug.contains("fixture-private-value"));
        let request = RpcRequest::new(
            RpcCredential::Host([1; 32]),
            RpcCall::Syscall(Box::new(call)),
        );
        let frame = crate::framing::encode_frame(&request).unwrap();
        let decoded = crate::framing::decode_frame::<RpcRequest>(&frame).unwrap();
        assert!(decoded.is_current());
        assert!(decoded.call == request.call);
    }
}
