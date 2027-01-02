use super::*;
use crate::routes::mcp::MAX_MCP_BODY_BYTES;
use axum::body::{Bytes, HttpBody};
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use http_body::Frame;
use std::io::{Read, Write};
use std::pin::Pin;
use std::task::{Context, Poll};

const LIMIT: usize = MAX_MCP_BODY_BYTES;
const PING: &[u8] = br#"{"jsonrpc":"2.0","id":17,"method":"ping"}"#;

#[test]
fn submission_limits_in_contract_follow_http_body_limits() {
    use crate::routes::mcp::{MAX_GZIP_COMPRESSED_BODY_BYTES, MAX_VERIFICATION_JOB_BODY_BYTES};

    let contract = include_str!("../../../../../docs/INTERFACE_CONTRACT.md");
    for (label, bytes) in [
        ("MCP HTTP 请求体", MAX_MCP_BODY_BYTES),
        ("REST 核验请求体", MAX_VERIFICATION_JOB_BODY_BYTES),
        ("Host gzip 压缩体", MAX_GZIP_COMPRESSED_BODY_BYTES),
    ] {
        let expected = format!("| {label} | {} MiB（{bytes}） |", bytes / (1024 * 1024));
        assert!(contract.contains(&expected), "missing {expected}");
    }
    let guide = include_str!("../../../../../docs/MEMBER_ONBOARDING.md");
    for (label, bytes) in [
        ("Host 的 JSON 正文上限为", MAX_MCP_BODY_BYTES),
        ("gzip 压缩体上限为", MAX_GZIP_COMPRESSED_BODY_BYTES),
    ] {
        let expected = format!("{label} {} MiB", bytes / (1024 * 1024));
        assert!(guide.contains(&expected), "missing {expected}");
    }
}

fn app() -> Router {
    build_router(state_with(&[RouteGroup::Mcp]).with_mcp_service(Some(Arc::new(StubMcp))))
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn post(body: impl Into<Body>, coding: &str) -> Request<Body> {
    Request::post("/mcp")
        .header(header::AUTHORIZATION, "Bearer member")
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CONTENT_ENCODING, coding)
        .body(body.into())
        .unwrap()
}

// No size hint. Some tests deliberately forbid polling past the offending frame.
struct Frames {
    chunks: std::vec::IntoIter<Bytes>,
    allow_eof: bool,
}

impl HttpBody for Frames {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let chunk = self.chunks.next();
        assert!(chunk.is_some() || self.allow_eof, "polled past rejection");
        Poll::Ready(chunk.map(|bytes| Ok(Frame::data(bytes))))
    }
}

fn frames(chunks: Vec<Bytes>, allow_eof: bool) -> Body {
    Body::new(Frames {
        chunks: chunks.into_iter(),
        allow_eof,
    })
}

#[tokio::test]
async fn gzip_members_and_fragmented_headers_form_one_json_request() {
    let mut bytes = gzip(&PING[..9]);
    bytes.extend(gzip(&PING[9..]));
    let chunks = bytes.chunks(1).map(Bytes::copy_from_slice).collect();
    let (status, headers, body) = call(app(), post(frames(chunks, true), "GZip")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["id"], 17);
    assert!(!headers.contains_key(header::CONTENT_ENCODING));
    assert!(!header_text(&headers, "x-proofmesh-tools-hash").is_empty());
    assert_security_headers(&headers);
}

#[tokio::test]
async fn empty_corrupt_truncated_or_trailing_bytes_never_dispatch_a_valid_prefix() {
    let good = gzip(PING);
    let mut flags = good.clone();
    flags[3] |= 0x80;
    let mut crc = good.clone();
    crc[good.len() - 8] ^= 1;
    let mut size = good.clone();
    size[good.len() - 4] ^= 1;
    for data in [
        Vec::new(),
        gzip(b""),
        gzip(b"{"),
        PING.to_vec(),
        flags,
        crc.clone(),
        size,
        good[..good.len() - 1].to_vec(),
        [good.as_slice(), b"junk"].concat(),
        [good.as_slice(), crc.as_slice()].concat(),
    ] {
        let (status, headers, body) = call(app(), post(data, "gzip")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json(&body)["error"]["code"], -32700);
        assert!(!header_text(&headers, "x-proofmesh-tools-hash").is_empty());
    }
}

#[tokio::test]
async fn authenticate_and_validate_media_type_before_reading_or_decoding() {
    let unread = || frames(vec![], false);
    let mut cross_origin = post(unread(), "gzip");
    cross_origin
        .headers_mut()
        .insert(header::ORIGIN, "https://other.invalid".parse().unwrap());
    assert_eq!(call(app(), cross_origin).await.0, StatusCode::FORBIDDEN);
    let mut req = post(unread(), "br");
    req.headers_mut().remove(header::AUTHORIZATION);
    assert_eq!(call(app(), req).await.0, StatusCode::UNAUTHORIZED);
    let mut req = post(unread(), "gzip");
    req.headers_mut()
        .insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
    let (status, _, body) = call(app(), req).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(json(&body)["error"], "expected application/json");
    for coding in ["br", "gzip, identity", "gzip, gzip", "", "gzip;q=1", "gzip"] {
        let mut req = post(unread(), coding);
        if coding == "gzip" {
            req.headers_mut()
                .append(header::CONTENT_ENCODING, "gzip".parse().unwrap());
        }
        let (status, headers, body) = call(app(), req).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(headers[header::ACCEPT_ENCODING], "gzip, identity");
        assert_eq!(json(&body)["error"], "unsupported content-encoding");
    }
}

#[tokio::test]
async fn decoded_limit_is_inclusive_and_shared_by_all_members() {
    let mut text = PING.to_vec();
    text.resize(LIMIT, b' ');
    let at_limit = gzip(&text);
    for request in [
        post(text.clone(), "identity"),
        post(at_limit.clone(), "gzip"),
    ] {
        assert_eq!(call(app(), request).await.0, StatusCode::OK);
    }
    text.push(b' ');
    let bomb = gzip(&text);
    assert!(bomb.len() < LIMIT / 100);
    let across_members = [at_limit, gzip(b" ")].concat();
    for request in [
        post(text, "identity"),
        post(bomb, "gzip"),
        post(across_members, "gzip"),
    ] {
        let (status, _, body) = call(app(), request).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(json(&body)["error"], "request too large");
    }
}

#[tokio::test]
async fn rejects_oversized_wire_or_expansion_without_waiting_for_eof() {
    let mut declared = post(frames(vec![], false), "gzip");
    declared
        .headers_mut()
        .insert(header::CONTENT_LENGTH, (LIMIT + 1).into());
    let expansion = gzip(&vec![b' '; LIMIT + 1]);
    let mut wire = GzEncoder::new(Vec::new(), Compression::none());
    wire.write_all(&vec![b' '; LIMIT]).unwrap();
    let wire = Bytes::from(wire.finish().unwrap());
    assert!(wire.len() > LIMIT);
    for request in [
        declared,
        post(
            frames(vec![wire.slice(..LIMIT), wire.slice(LIMIT..)], false),
            "gzip",
        ),
        post(frames(vec![expansion.into()], false), "gzip"),
    ] {
        assert_eq!(call(app(), request).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    }
}

#[tokio::test]
async fn response_encoding_is_independent_of_request_encoding() {
    let normal = || post_json("/mcp", Some("member"), json(PING));
    let (status, plain_headers, expected) = call(app(), normal()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!plain_headers.contains_key(header::CONTENT_ENCODING));
    assert_eq!(json(&expected)["id"], 17);
    for (accept, compressed) in [
        ("gzip", true),
        ("br, GZip;q=0.7", true),
        ("gzip;q=0", false),
        ("gzip;q=0.2, identity;q=1", false),
        ("identity", false),
        ("notgzip", false),
    ] {
        let mut req = normal();
        req.headers_mut()
            .insert(header::ACCEPT_ENCODING, accept.parse().unwrap());
        let (status, headers, body) = call(app(), req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        for name in [
            "x-proofmesh-tools-hash",
            "x-proofmesh-version",
            "x-proofmesh-client-version",
        ] {
            assert_eq!(headers[name], plain_headers[name]);
        }
        assert!(headers[header::VARY]
            .to_str()
            .unwrap()
            .eq_ignore_ascii_case("accept-encoding"));
        if compressed {
            assert_eq!(headers[header::CONTENT_ENCODING], "gzip");
            assert!(!headers.contains_key(header::CONTENT_LENGTH));
            let mut decoded = Vec::new();
            GzDecoder::new(&body[..]).read_to_end(&mut decoded).unwrap();
            assert_eq!(decoded, expected);
        } else {
            assert!(!headers.contains_key(header::CONTENT_ENCODING));
            assert_eq!(body, expected);
        }
    }
    let mut notification = post(
        gzip(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
        "gzip",
    );
    notification
        .headers_mut()
        .insert(header::ACCEPT_ENCODING, "gzip".parse().unwrap());
    let (status, headers, body) = call(app(), notification).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(body.is_empty());
    assert!(!headers.contains_key(header::CONTENT_ENCODING));
}

#[tokio::test]
async fn verification_jobs_reject_multiple_gzip_members_even_when_the_json_is_valid() {
    let bytes = [gzip(&PING[..9]), gzip(&PING[9..])].concat();
    let mut request = post(bytes, "gzip");
    *request.uri_mut() = "/api/verification-jobs".parse().unwrap();
    let (status, _, body) = call(app(), request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json(&body)["error"], "invalid gzip body");
}

#[tokio::test]
async fn verification_jobs_do_not_inherit_the_mcp_codec() {
    let mut request = post(gzip(b"not-json"), "gzip");
    *request.uri_mut() = "/api/verification-jobs".parse().unwrap();
    request
        .headers_mut()
        .insert(header::ACCEPT_ENCODING, "gzip".parse().unwrap());
    let (status, headers, body) = call(app(), request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json(&body)["error"], "invalid JSON body");
    assert!(!headers.contains_key(header::CONTENT_ENCODING));
}

#[tokio::test]
async fn api_json_responses_above_threshold_negotiate_gzip_without_compressing_errors() {
    let router = build_router(state_with(&[RouteGroup::Runtime, RouteGroup::Health]));
    let plain_req = Request::get("/api/runtime").body(Body::empty()).unwrap();
    let (plain_status, plain_headers, plain_body) = call(router.clone(), plain_req).await;
    assert_eq!(plain_status, StatusCode::OK);
    assert!(!plain_headers.contains_key(header::CONTENT_ENCODING));
    assert!(
        plain_body.len() >= 512,
        "expected /api/runtime payload >= 512B, got {}",
        plain_body.len()
    );

    let gzip_req = Request::get("/api/runtime")
        .header(header::ACCEPT_ENCODING, "gzip")
        .body(Body::empty())
        .unwrap();
    let (status, headers, body) = call(router.clone(), gzip_req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_ENCODING], "gzip");
    assert!(headers.contains_key(header::ETAG));
    let mut decoded = Vec::new();
    GzDecoder::new(&body[..]).read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, plain_body);

    // 401 errors must not be compressed.
    let unauth_req = Request::get("/api/health")
        .header(header::ACCEPT_ENCODING, "gzip")
        .body(Body::empty())
        .unwrap();
    let (err_status, err_headers, _) = call(router, unauth_req).await;
    assert_eq!(err_status, StatusCode::UNAUTHORIZED);
    assert!(!err_headers.contains_key(header::CONTENT_ENCODING));
}
