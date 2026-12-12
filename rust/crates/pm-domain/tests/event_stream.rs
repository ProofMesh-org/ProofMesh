use pm_domain::event_stream::{event_id, Reader};
use serde_json::{json, Value};

const TRACE: &str = include_str!("../../../../contracts/events/trace.jsonl");
const LEGACY: &str = include_str!("../../../../contracts/events/legacy.jsonl");

#[test]
fn offline_trace_round_trips_and_retries_keep_identity() {
    let mut reader = Reader::default();
    let rows: Vec<_> = TRACE
        .lines()
        .enumerate()
        .map(|(i, line)| {
            let row = reader.read(line.as_bytes(), None).unwrap();
            let f = row.fields();
            assert_eq!(f, &serde_json::from_str::<Value>(line).unwrap());
            assert_eq!(
                f["event_id"],
                event_id(f["service"].as_str().unwrap(), &format!("fixture-{i}"))
            );
            assert_eq!(reader.read(row.json_line().as_bytes(), None).unwrap(), row);
            row
        })
        .collect();
    assert_eq!(rows.len(), 7);
    for i in [1, 3, 4, 5, 6] {
        for field in ["trace_id", "task_id", "job_id"] {
            assert!(rows[0].fields()[field].is_string());
            assert_eq!(rows[0].fields()[field], rows[i].fields()[field]);
        }
    }
    assert_eq!(
        rows[5].fields()["outbox_key"],
        rows[6].fields()["outbox_key"]
    );
    let legacy = reader.read(LEGACY.as_bytes(), None).unwrap();
    assert_eq!(legacy.fields()["task_id"], rows[0].fields()["task_id"]);
    assert!(legacy.fields()["stored_ms"].is_null());
    assert_eq!(
        legacy.fields()["event_id"],
        reader.read(LEGACY.as_bytes(), Some(123)).unwrap().fields()["event_id"]
    );
    let mut retry = rows[6].fields().clone();
    retry["stored_ms"] = json!(1797000009999_u64);
    assert_eq!(
        reader
            .read(retry.to_string().as_bytes(), None)
            .unwrap()
            .fields()["event_id"],
        rows[6].fields()["event_id"]
    );
}

#[test]
fn quarantine_does_not_poison_the_next_record() {
    let mut reader = Reader::default();
    assert!(reader.read(br#"{"schema":"pm.event.v99"}"#, None).is_none());
    for bad in [
        b"{".as_slice(),
        br#"{"schema":"pm.event.v2"}"#,
        &vec![b'x'; 65537],
    ] {
        assert!(reader.read(bad, None).is_none());
    }
    assert!(reader.read(LEGACY.as_bytes(), None).is_some());
    assert_eq!((reader.unsupported, reader.malformed), (1, 3));
}

#[test]
fn persistence_and_export_discard_opaque_input() {
    for line in [LEGACY, TRACE.lines().next().unwrap()] {
        let mut raw: Value = serde_json::from_str(line).unwrap();
        raw["future_optional"] = json!("Bearer FAKE_ABCD");
        raw["detail"] = json!({"state":"/synthetic/private","attempt":"FAKE_ABCD","proof_body":"theorem sample : True := by trivial", "duration_ms":4});
        let safe = Reader::default()
            .read(raw.to_string().as_bytes(), None)
            .unwrap();
        for text in [safe.json_line(), serde_json::to_string(&safe).unwrap()] {
            for forbidden in [
                "FAKE_ABCD",
                "synthetic/private",
                "theorem",
                "future_optional",
            ] {
                assert!(!text.contains(forbidden));
            }
            assert!(text.contains("duration_ms"));
        }
        assert!(safe.fields()["detail"].to_string().len() <= 256);
    }
}

#[test]
fn producers_reconstruct_the_same_record_after_restart() {
    use pm_domain::event_stream::Record;
    let source = json!({"service":"pm-host","stage":"host.accept","stream":"diagnostic",
        "source_ms":1797000000000_u64,"task_id":"task-1","job_id":"job-1","trace_id":"trace-1",
        "request_id":"request-0","secret":"Bearer FAKE_CREDENTIAL", "detail":{"duration_ms":2,"proof":"theorem secret","path":"/private/fixture"}});
    let original = Record::from_source(source.clone(), "fixture-0", 1797000000005).unwrap();
    assert_eq!(
        original.fields(),
        &serde_json::from_str::<Value>(TRACE.lines().next().unwrap()).unwrap()
    );
    let retry = Record::from_source(source.clone(), "fixture-0", 1797000000010).unwrap();
    assert_eq!(original.fields()["event_id"], retry.fields()["event_id"]);
    assert!(Record::from_source(source, "", 0).is_none());
}
