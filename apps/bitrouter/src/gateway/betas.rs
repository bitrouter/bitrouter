//! Values of the `anthropic-beta` header.

use http::{HeaderMap, HeaderValue};

const HEADER: &str = "anthropic-beta";

/// Remove the betas that `ends_here` names and return them. Some upstreams
/// refuse a beta that they do not know.
pub(crate) fn take(headers: &mut HeaderMap, ends_here: impl Fn(&str) -> bool) -> Vec<String> {
    let values: Vec<HeaderValue> = headers.get_all(HEADER).iter().cloned().collect();
    headers.remove(HEADER);
    let mut taken = Vec::new();
    for value in values {
        let Ok(text) = value.to_str() else {
            headers.append(HEADER, value);
            continue;
        };
        let (ours, kept): (Vec<&str>, Vec<&str>) = text
            .split(',')
            .map(str::trim)
            .filter(|beta| !beta.is_empty())
            .partition(|beta| ends_here(beta));
        taken.extend(ours.into_iter().map(str::to_owned));
        if let Ok(value) = HeaderValue::from_str(&kept.join(","))
            && !kept.is_empty()
        {
            headers.append(HEADER, value);
        }
    }
    taken
}
