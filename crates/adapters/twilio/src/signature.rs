//! Twilio request validation (`X-Twilio-Signature`): Base64 of
//! HMAC-SHA1(auth token, full URL + each POST parameter's name and value,
//! sorted by name). Compared in constant time.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, Mac};
use sha1::Sha1;

type HmacSha1 = Hmac<Sha1>;

fn mac(auth_token: &str, url: &str, params: &[(String, String)]) -> HmacSha1 {
    let mut sorted: Vec<&(String, String)> = params.iter().collect();
    sorted.sort_by(|a, b| {
        a.0.as_bytes()
            .cmp(b.0.as_bytes())
            .then(a.1.as_bytes().cmp(b.1.as_bytes()))
    });
    let mut m = HmacSha1::new_from_slice(auth_token.as_bytes()).expect("HMAC takes any key length");
    m.update(url.as_bytes());
    for (k, v) in sorted {
        m.update(k.as_bytes());
        m.update(v.as_bytes());
    }
    m
}

/// The signature Twilio would send for this request.
pub fn sign(auth_token: &str, url: &str, params: &[(String, String)]) -> String {
    STANDARD.encode(mac(auth_token, url, params).finalize().into_bytes())
}

/// Whether `signature` is Twilio's for this request.
pub fn is_valid(auth_token: &str, url: &str, params: &[(String, String)], signature: &str) -> bool {
    let Ok(given) = STANDARD.decode(signature.trim()) else {
        return false;
    };
    mac(auth_token, url, params).verify_slice(&given).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example from Twilio's security documentation.
    #[test]
    fn matches_twilios_documented_example() {
        let token = "12345";
        let url = "https://mycompany.com/myapp.php?foo=1&bar=2";
        let params: Vec<(String, String)> = [
            ("CallSid", "CA1234567890ABCDE"),
            ("Caller", "+12349013030"),
            ("Digits", "1234"),
            ("From", "+12349013030"),
            ("To", "+18005551212"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let expected = "0/KCTR6DLpKmkAf8muzZqo1nDgQ=";
        assert_eq!(sign(token, url, &params), expected);
        assert!(is_valid(token, url, &params, expected));
    }

    #[test]
    fn any_change_invalidates() {
        let params = vec![("CallStatus".to_string(), "completed".to_string())];
        let good = sign("tok", "https://x.example/twilio/status?call=c1", &params);
        assert!(is_valid(
            "tok",
            "https://x.example/twilio/status?call=c1",
            &params,
            &good
        ));
        assert!(!is_valid(
            "tok",
            "https://x.example/twilio/status?call=c2",
            &params,
            &good
        ));
        assert!(!is_valid(
            "other",
            "https://x.example/twilio/status?call=c1",
            &params,
            &good
        ));
        let forged = vec![("CallStatus".to_string(), "in-progress".to_string())];
        assert!(!is_valid(
            "tok",
            "https://x.example/twilio/status?call=c1",
            &forged,
            &good
        ));
        assert!(!is_valid(
            "tok",
            "https://x.example/twilio/status?call=c1",
            &params,
            "not base64!"
        ));
    }
}
