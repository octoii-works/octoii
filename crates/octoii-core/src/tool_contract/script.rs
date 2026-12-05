use crate::schema::named_key;
use bytes::Bytes;

pub fn script_key(outer_call_id: &str) -> Bytes {
    named_key("script/", outer_call_id)
}

pub fn script_call_id(outer_id: &str, id: u32) -> String {
    format!("script-{outer_id}-{id}")
}
