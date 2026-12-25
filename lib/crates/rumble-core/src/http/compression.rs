//! Compressed responses.

use std::io::Write;

use flate2::Compression;
use flate2::write::GzEncoder;

use super::{Body, HttpRequest, HttpResponse};

/// Bodies below this many bytes are not worth compressing.
const MIN_SIZE: usize = 1024;

/// Gzips a whole body over 1 KiB for a client accepting gzip. Event
/// streams stay as they are: each event must reach the client at once.
pub(super) fn compress(request: &HttpRequest, mut response: HttpResponse) -> HttpResponse {
    let Body::Bytes(bytes) = &response.body else { return response };
    let encoded = response.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-encoding"));
    if encoded || bytes.len() < MIN_SIZE || !accepts_gzip(request.header("accept-encoding")) {
        return response;
    }

    let mut encoder = GzEncoder::new(Vec::with_capacity(bytes.len() / 4), Compression::new(4));
    let Ok(gz) = encoder.write_all(bytes).and_then(|_| encoder.finish()) else { return response };
    response.body = Body::Bytes(gz);
    response.headers.retain(|(k, _)| !k.eq_ignore_ascii_case("content-length"));
    response.headers.push(("content-encoding".into(), "gzip".into()));
    response.headers.push(("vary".into(), "Accept-Encoding".into()));
    response
}

/// Whether `Accept-Encoding` allows gzip (`gzip`, `x-gzip` or `*`, q > 0).
fn accepts_gzip(header: Option<&str>) -> bool {
    header.is_some_and(|h| {
        h.split(',').any(|part| {
            let mut it = part.split(';');
            let coding = it.next().unwrap_or("").trim().to_ascii_lowercase();
            let q =
                it.find_map(|p| p.trim().strip_prefix("q=").and_then(|q| q.trim().parse::<f32>().ok())).unwrap_or(1.0);

            matches!(coding.as_str(), "gzip" | "x-gzip" | "*") && q > 0.0
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiates_gzip() {
        assert!(accepts_gzip(Some("gzip, deflate, br, zstd")));
        assert!(accepts_gzip(Some("br;q=1.0, gzip;q=0.8")));
        assert!(!accepts_gzip(Some("gzip;q=0, br")));
        assert!(!accepts_gzip(Some("identity")));
        assert!(!accepts_gzip(None));
    }
}
