//! Caller identity in standalone request envelopes. Do not walk through content,
//! tool arguments, schemas, search references or provider-issued resource IDs.
use serde_json::Value;

pub(super) mod responses;

// The direct tool endpoints support provider extensions. Match common spelling
// variants, including multipart names such as metadata[user_id].
pub(super) fn caller_field(name: &str) -> bool {
    let mut key = name
        .split(['[', '.'])
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    key.retain(|c| !matches!(c, '-' | '_'));
    let key = key.strip_prefix("xcodex").unwrap_or(&key);
    matches!(
        key,
        "metadata"
            | "clientmetadata"
            | "turnmetadata"
            | "customtag"
            | "user"
            | "userid"
            | "username"
            | "email"
            | "useremail"
            | "enduser"
            | "enduserid"
            | "safetyidentifier"
            | "sessionid"
            | "conversationid"
            | "threadid"
            | "parentthreadid"
            | "rootturnid"
            | "turnid"
            | "windowid"
            | "installationid"
            | "deviceid"
            | "oaideviceid"
            | "xdeviceid"
            | "clientid"
            | "accountid"
            | "chatgptaccountid"
            | "promptcachekey"
            | "clientsecret"
            | "requestid"
            | "xclientrequestid"
            | "useragent"
            | "originator"
            | "authorization"
            | "cookie"
            | "xforwardedfor"
            | "xrealip"
            | "apikey"
    )
}

pub(super) fn strip_caller_fields(value: &mut Value) {
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|key, _| !caller_field(key));
    }
}
