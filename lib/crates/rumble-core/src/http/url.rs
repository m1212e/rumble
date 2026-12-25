//! Reading the URLs of requests, which hosts pass as a path or in full.

/// The path of a URL, without query and fragment.
pub(crate) fn path(url: &str) -> &str {
    let url = url.split(['?', '#']).next().unwrap_or("");
    let Some((_, rest)) = url.split_once("://") else { return url };
    rest.find('/').map_or("/", |start| &rest[start..])
}

/// The scheme and host of a full URL; nothing for a path.
pub(crate) fn origin(url: &str) -> &str {
    let Some((scheme, rest)) = url.split_once("://") else { return "" };
    let host = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    &url[..scheme.len() + "://".len() + host]
}

/// The host of a full URL, without credentials.
pub(crate) fn host(url: &str) -> &str {
    let authority = origin(url).split_once("://").map_or("", |(_, authority)| authority);
    authority.rsplit_once('@').map_or(authority, |(_, host)| host)
}

/// The decoded segments of a path, empty ones left out.
pub(crate) fn segments(path: &str) -> Vec<String> {
    path.split('/').filter(|segment| !segment.is_empty()).map(decode).collect()
}

/// The names and values of the query string.
pub(crate) fn query_params(url: &str) -> Vec<(String, String)> {
    let Some((_, query)) = url.split_once('?') else { return vec![] };
    // a `+` is a space in a query string only
    let decode_form = |text: &str| decode(&text.replace('+', " "));

    query
        .split('#')
        .next()
        .unwrap_or("")
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode_form(name), decode_form(value))
        })
        .collect()
}

/// Decodes `%20` and the like; what is no valid escape stays as it is.
pub(crate) fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%')
            .then(|| bytes.get(i + 1..i + 3))
            .flatten()
            .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))
            .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());

        out.push(escaped.unwrap_or(bytes[i]));
        i += if escaped.is_some() { 3 } else { 1 };
    }

    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_urls_apart() {
        for url in ["/api/x?y=/z", "https://a.example/api/x#y", "http://u:p@a.example:80/api/x"] {
            assert_eq!(path(url), "/api/x");
        }

        assert_eq!((path("https://a.example"), path("https://a.example?x")), ("/", "/"));
        assert_eq!((origin("https://a.example/mcp"), origin("/mcp")), ("https://a.example", ""));
        assert_eq!((host("http://u:p@a.example:80/x"), host("https://a.example?x=/")), ("a.example:80", "a.example"));
    }

    #[test]
    fn decodes_query_strings() {
        let p = query_params("/graphql?query=%7B%20a%20%7D&x=1+2&bad=%zz&end=%4&sign=%+1");
        assert_eq!(p[0], ("query".into(), "{ a }".into()));
        assert_eq!(p[1], ("x".into(), "1 2".into()));
        assert_eq!(p[2], ("bad".into(), "%zz".into()));
        assert_eq!(p[3], ("end".into(), "%4".into()));
        assert_eq!(p[4], ("sign".into(), "% 1".into()));
    }

    #[test]
    fn a_plus_in_a_path_is_a_plus() {
        assert_eq!(segments("/user/a+b%2Fc/"), ["user", "a+b/c"]);
    }
}
