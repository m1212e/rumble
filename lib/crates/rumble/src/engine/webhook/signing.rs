//! The secret of a subscription, which signs its messages as Standard Webhooks
//! says: <https://www.standardwebhooks.com>.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::{HeaderMap, HeaderName, HeaderValue};
use standardwebhooks::{
    HEADER_WEBHOOK_CHALLENGE, HEADER_WEBHOOK_CHALLENGE_RESPONSE, HEADER_WEBHOOK_ID, HEADER_WEBHOOK_SIGNATURE,
    HEADER_WEBHOOK_TIMESTAMP, Webhook,
};

use crate::engine::Error;

const PREFIX: &str = "whsec_";

/// The specification allows 24 to 64 bytes.
const LENGTH: usize = 32;

pub(super) struct Secret {
    /// `whsec_` and the key in base64.
    text: String,

    key: Webhook,
}

impl Secret {
    pub(super) fn random() -> Self {
        let text = format!("{PREFIX}{}", random_text());
        let key = Webhook::new(&text).expect("a key in base64");
        Self { text, key }
    }

    /// The secret a caller chose.
    pub(super) fn given(text: String) -> Result<Self, Error> {
        let bytes = text.strip_prefix(PREFIX).and_then(|key| STANDARD.decode(key).ok());
        let key = bytes.filter(|bytes| (24..=64).contains(&bytes.len())).and_then(|b| Webhook::from_bytes(b).ok());
        let refused = || Error::new("`secret` must be `whsec_` and 24 to 64 random bytes in base64");
        Ok(Self { key: key.ok_or_else(refused)?, text })
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }

    /// The headers of the message `id`, sent now.
    pub(super) fn sign(&self, id: &str, body: &str) -> Result<HeaderMap, Error> {
        let now = jiff::Timestamp::now().as_second();
        let signature = self.key.sign(id, now, body.as_bytes()).map_err(|e| Error::internal(e.to_string()))?;
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("content-type", "application/json"),
            ("subscription-protocol", "callback/1.0"),
            (HEADER_WEBHOOK_ID, id),
            (HEADER_WEBHOOK_TIMESTAMP, &now.to_string()),
            (HEADER_WEBHOOK_SIGNATURE, &signature),
        ] {
            headers.insert(HeaderName::from_static(name), header(value)?);
        }

        Ok(headers)
    }
}

/// A question only someone with the secret can answer.
pub(super) struct Challenge(String);

impl Challenge {
    pub(super) fn random() -> Self {
        Self(random_text())
    }

    pub(super) fn ask(&self, headers: &mut HeaderMap) -> Result<(), Error> {
        headers.insert(HeaderName::from_static(HEADER_WEBHOOK_CHALLENGE), header(&self.0)?);
        Ok(())
    }

    /// Whether the headers of an answer show that the target has `secret`.
    pub(super) fn is_met(&self, secret: &Secret, headers: &HeaderMap) -> bool {
        let answer = headers.get(HEADER_WEBHOOK_CHALLENGE_RESPONSE).and_then(|answer| answer.to_str().ok());
        answer.is_some_and(|answer| secret.key.verify_endpoint_verification_response(&self.0, answer).is_ok())
    }
}

/// Random bytes from the host, in base64.
fn random_text() -> String {
    STANDARD.encode(nanoid::rngs::default(LENGTH))
}

fn header(value: &str) -> Result<HeaderValue, Error> {
    HeaderValue::from_str(value).map_err(|e| Error::internal(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_receiver_verifies_what_is_signed() {
        let secret = Secret::random();
        let headers = secret.sign("m1", "{}").unwrap();
        let receiver = Webhook::new(secret.text()).unwrap();
        receiver.verify(b"{}", &headers).unwrap();
        assert!(receiver.verify(b"{ }", &headers).is_err(), "another body");
        assert!(Webhook::new(Secret::random().text()).unwrap().verify(b"{}", &headers).is_err(), "another secret");
    }

    #[test]
    fn secrets_of_callers_are_long_enough() {
        let of = |length: usize| format!("whsec_{}", STANDARD.encode(vec![7; length]));
        for refused in [String::new(), "whsec_".into(), "whsec_?".into(), of(23), of(65), of(32).replace("whsec_", "")]
        {
            assert!(Secret::given(refused.clone()).is_err(), "{refused}");
        }

        for secret in [of(24), of(64)] {
            assert_eq!(Secret::given(secret.clone()).unwrap().text(), secret);
        }
    }
}
