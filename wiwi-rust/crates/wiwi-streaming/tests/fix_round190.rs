//! Port of tests/test_fix_round190.py — iter_sse_events must flush the
//! parser at end of stream so the final frame (e.g. [DONE]) is not dropped
//! (AUDIT #565).

use futures::StreamExt;
use wiwi_streaming::iter_sse_events;

async fn collect(lines: Vec<&str>) -> Vec<(String, String)> {
    let owned: Vec<String> = lines.into_iter().map(str::to_string).collect();
    let src = futures::stream::iter(owned.into_iter().map(Ok::<String, std::io::Error>));
    iter_sse_events(src).map(|r| r.unwrap()).collect().await
}

#[tokio::test]
async fn test_final_frame_without_a_trailing_blank_line_is_emitted() {
    assert_eq!(
        collect(vec!["data: {\"a\": 1}", "", "data: [DONE]"]).await,
        vec![
            ("".to_string(), "{\"a\": 1}".to_string()),
            ("".to_string(), "[DONE]".to_string()),
        ]
    );
}

#[tokio::test]
async fn test_final_event_name_survives_the_flush() {
    assert_eq!(
        collect(vec![
            "data: {\"a\": 1}",
            "",
            "event: message_stop",
            "data: {\"type\": \"message_stop\"}",
        ])
        .await,
        vec![
            ("".to_string(), "{\"a\": 1}".to_string()),
            (
                "message_stop".to_string(),
                "{\"type\": \"message_stop\"}".to_string(),
            ),
        ]
    );
}

#[tokio::test]
async fn test_trailing_blank_line_does_not_duplicate_the_frame() {
    assert_eq!(
        collect(vec!["data: {\"a\": 1}", "", "data: [DONE]", ""]).await,
        vec![
            ("".to_string(), "{\"a\": 1}".to_string()),
            ("".to_string(), "[DONE]".to_string()),
        ]
    );
}

#[tokio::test]
async fn test_multi_line_data_is_joined_and_flushed() {
    assert_eq!(
        collect(vec!["data: a", "data: b"]).await,
        vec![("".to_string(), "a\nb".to_string())]
    );
}

#[tokio::test]
async fn test_empty_stream_yields_nothing() {
    assert!(collect(vec![]).await.is_empty());
}

#[tokio::test]
async fn test_comment_only_tail_is_not_emitted() {
    assert_eq!(
        collect(vec!["data: {\"a\": 1}", "", ": heartbeat"]).await,
        vec![("".to_string(), "{\"a\": 1}".to_string())]
    );
}

#[tokio::test]
async fn test_last_frame_is_not_lost_after_an_earlier_blank_boundary() {
    assert_eq!(
        collect(vec!["data: one", "", "data: two"]).await,
        vec![
            ("".to_string(), "one".to_string()),
            ("".to_string(), "two".to_string()),
        ]
    );
}
