use crate::etag::*;
use http::HeaderMap;
use http::header::IF_MATCH;

fn if_match(values: &[&str]) -> IfMatch {
    let mut headers = HeaderMap::new();
    for v in values {
        headers.append(IF_MATCH, v.parse().unwrap());
    }
    IfMatch::from_headers(&headers)
}

/// RFC 9110 section 8.8.3: a strong tag is a quoted opaque string without quotes, spaces or
/// controls; the figure 2 tag of RFC 9725 is `"xyzzy"`.
#[test]
fn strong_entity_tags_are_quoted_and_checked() {
    let tag = EntityTag::parse("\"xyzzy\"").unwrap();
    assert_eq!(tag.value(), "xyzzy");
    assert_eq!(tag.header_value(), "\"xyzzy\"");
    assert_eq!(tag.to_string(), "\"xyzzy\"");
    assert!(EntityTag::parse("xyzzy").is_none(), "unquoted");
    assert!(EntityTag::parse("W/\"xyzzy\"").is_none(), "weak");
    assert!(EntityTag::new("a b").is_none());
    assert!(EntityTag::new("a\"b").is_none());
    assert!(EntityTag::new("").is_some(), "the empty tag is allowed");
}

/// RFC 9110 section 13.1.1: `*` holds for any current representation, a list holds when one of
/// its tags matches strongly (a weak tag never does); RFC 9725 figure 4 writes the restart's
/// field as `"*"`, read as `*`.
#[test]
fn if_match_holds_for_star_or_a_matching_strong_tag() {
    let current = EntityTag::new("xyzzy").unwrap();
    assert_eq!(if_match(&[]), IfMatch::Missing);
    assert!(!IfMatch::Missing.holds(&current));
    assert_eq!(if_match(&["*"]), IfMatch::Any);
    assert_eq!(if_match(&["\"*\""]), IfMatch::Any);
    assert!(if_match(&["*"]).holds(&current));
    assert!(if_match(&["\"xyzzy\""]).holds(&current));
    assert!(if_match(&["\"abc\", \"xyzzy\""]).holds(&current));
    assert!(
        if_match(&["\"abc\"", "\"xyzzy\""]).holds(&current),
        "two fields are one list"
    );
    assert!(!if_match(&["\"abc\""]).holds(&current));
    assert!(
        !if_match(&["W/\"xyzzy\""]).holds(&current),
        "weak never matches strongly"
    );
    assert_eq!(if_match(&["xyzzy"]), IfMatch::Invalid);
    assert!(!IfMatch::Invalid.holds(&current));
}
