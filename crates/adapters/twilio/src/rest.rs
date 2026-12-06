//! Twilio's REST API for calls: create an outbound call whose TwiML
//! connects a bidirectional Media Stream back to Kiri, and end a call.

use std::time::Duration;

use kai_domain::voiceops::{CallId, CallStatus, PlacedCall, TelephonyError};
use serde_json::Value;

const API: &str = "https://api.twilio.com/2010-04-01";

/// Escapes text for an XML attribute value.
pub fn xml_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// TwiML that streams the call's audio both ways to `stream_url`, with the
/// call's ID and one-time token as stream parameters (Twilio puts them in
/// the stream's `start` message, never in a URL or log line).
pub fn connect_twiml(stream_url: &str, call_id: &CallId, token: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Response><Connect><Stream url=\"{}\"><Parameter name=\"call_id\" value=\"{}\"/><Parameter name=\"token\" value=\"{}\"/></Stream></Connect></Response>",
        xml_attr(stream_url),
        xml_attr(call_id.as_str()),
        xml_attr(token)
    )
}

#[derive(Clone)]
pub struct Rest {
    http: reqwest::Client,
    account_sid: String,
    auth_token: String,
}

/// Never prints the token.
impl std::fmt::Debug for Rest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Rest").finish_non_exhaustive()
    }
}

fn twilio_error(status: reqwest::StatusCode, body: &Value) -> TelephonyError {
    let message = body["message"].as_str().unwrap_or("no message");
    let code = body["code"]
        .as_i64()
        .map_or_else(String::new, |c| format!(" (Twilio error {c})"));
    let m = format!("HTTP {}: {message}{code}", status.as_u16());
    if status.is_server_error() {
        TelephonyError::Unavailable(m)
    } else {
        TelephonyError::Rejected(m)
    }
}

impl Rest {
    pub fn new(account_sid: String, auth_token: String) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent("kiri-voiceops")
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            http,
            account_sid,
            auth_token,
        })
    }

    pub fn auth_token(&self) -> &str {
        &self.auth_token
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_call(
        &self,
        to: &str,
        from: &str,
        twiml_url: &str,
        status_url: &str,
        ring_timeout_secs: u32,
        max_duration_secs: u32,
    ) -> Result<PlacedCall, TelephonyError> {
        // Twilio trial accounts refuse `Twiml`, `Timeout`, `TimeLimit` and
        // `StatusCallbackMethod`, so only parameters every account accepts
        // are sent: TwiML is fetched from `twiml_url` (POST is the default
        // for it and for status callbacks).
        let _ = (ring_timeout_secs, max_duration_secs);
        let form: Vec<(&str, &str)> = vec![
            ("To", to),
            ("From", from),
            ("Url", twiml_url),
            ("StatusCallback", status_url),
            ("StatusCallbackEvent", "initiated"),
            ("StatusCallbackEvent", "ringing"),
            ("StatusCallbackEvent", "answered"),
            ("StatusCallbackEvent", "completed"),
        ];
        let body: String = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .finish();
        let r = self
            .http
            .post(format!("{API}/Accounts/{}/Calls.json", self.account_sid))
            .basic_auth(&self.account_sid, Some(&self.auth_token))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|e| TelephonyError::Unavailable(e.without_url().to_string()))?;
        let status = r.status();
        let json: Value = r.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(twilio_error(status, &json));
        }
        let sid = json["sid"]
            .as_str()
            .filter(|s| s.starts_with("CA"))
            .ok_or_else(|| {
                TelephonyError::Unavailable("Twilio answered without a call SID".into())
            })?;
        Ok(PlacedCall {
            provider_call_id: sid.to_owned(),
            status: CallStatus::parse(json["status"].as_str().unwrap_or("queued")),
        })
    }

    /// Ends a call: `completed` hangs up a connected call; a call still
    /// queued or ringing needs `canceled`.
    pub async fn end_call(&self, sid: &str) -> Result<(), TelephonyError> {
        if !sid.starts_with("CA") || !sid.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(TelephonyError::Rejected("not a call SID".into()));
        }
        let mut last = None;
        for status in ["completed", "canceled"] {
            let r = self
                .http
                .post(format!(
                    "{API}/Accounts/{}/Calls/{sid}.json",
                    self.account_sid
                ))
                .basic_auth(&self.account_sid, Some(&self.auth_token))
                .form(&[("Status", status)])
                .send()
                .await
                .map_err(|e| TelephonyError::Unavailable(e.without_url().to_string()))?;
            if r.status().is_success() {
                return Ok(());
            }
            let code = r.status();
            let json: Value = r.json().await.unwrap_or(Value::Null);
            last = Some(twilio_error(code, &json));
        }
        Err(last.expect("tried at least once"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twiml_escapes_everything_it_interpolates() {
        let id = CallId::new("call-1-2").unwrap();
        let t = connect_twiml(
            "wss://kiri.example/twilio/media?a=1&b=\"2\"",
            &id,
            "tok<en>",
        );
        assert!(t.contains("url=\"wss://kiri.example/twilio/media?a=1&amp;b=&quot;2&quot;\""));
        assert!(t.contains("value=\"tok&lt;en&gt;\""));
        assert!(t.contains("<Connect><Stream"));
        assert_eq!(xml_attr("a\u{0}b"), "ab");
    }
}
