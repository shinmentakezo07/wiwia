use super::*;

#[test]
fn repair_closes_containers() {
    assert_eq!(
        repair_truncated_json(r#"{"a": [1, 2"#, None),
        r#"{"a": [1, 2]}"#
    );
    assert_eq!(repair_truncated_json(r#"{"a": "b"#, None), r#"{"a": "b"}"#);
}

#[test]
fn repair_trims_half_written_tokens() {
    // Mid-separator (AUDIT #482 cases).
    assert_eq!(repair_truncated_json(r#"{"a": 1,"#, None), r#"{"a": 1}"#);
    // Mid-key.
    assert_eq!(repair_truncated_json(r#"{"b":"#, None), r#"{}"#);
    // Mid-literal completes (only outside a string).
    assert_eq!(
        repair_truncated_json(r#"{"a": tru"#, None),
        r#"{"a": true}"#
    );
    // Mid-number drops the dangling token, and the passes above then
    // drop the key that owned it — the honest answer (no invented value).
    assert_eq!(repair_truncated_json(r#"{"n": 1."#, None), r#"{}"#);
}

#[test]
fn repair_handles_escape_runs_and_surrogates() {
    // Odd trailing backslash run is a dangling escape.
    assert_eq!(repair_truncated_json(r#"{"a": "x\"#, None), r#"{"a": "x"}"#);
    // Partial \u escape: strip the fresh backslash + hex tail, then close.
    assert_eq!(
        repair_truncated_json(r#"{"a": "\u00e"#, None),
        r#"{"a": ""}"#
    );
    // Dangling high surrogate escape is stripped (AUDIT #139).
    let r = repair_truncated_json(r#"{"a": "x\uD83D"#, None);
    assert!(!r.contains("\\uD83D"), "surrogate must be stripped: {r}");
    let v: Value = serde_json::from_str(&r).unwrap();
    assert_eq!(v["a"], "x");
}

#[test]
fn parse_partial_never_raises() {
    let (v, complete) = parse_partial("", None);
    assert!(!complete);
    assert!(v.is_object());
    let (v, complete) = parse_partial(r#"{"a": 1}"#, None);
    assert!(complete);
    assert_eq!(v["a"], 1);
    let (v, complete) = parse_partial(r#"{"a": 1, "b": "tru"#, None);
    assert!(!complete);
    assert_eq!(v["a"], 1);
    // The trailing tru is inside an OPEN string, so repair closes the
    // quote: it becomes the string value "tru" (literal completion only
    // applies outside strings).
    assert_eq!(v["b"], "tru");
    // A mid-literal OUTSIDE a string is completed.
    let (v, complete) = parse_partial(r#"{"a": 1, "b": tru"#, None);
    assert!(!complete);
    assert_eq!(v["b"], true);
}

#[test]
fn parser_feed_and_finalize() {
    let mut p = PartialJSONParser::new();
    p.feed(r#"{"city": "San"#);
    p.feed(r#" Francisco", "temp": 21"#);
    let v = p.finalize();
    assert_eq!(v["city"], "San Francisco");
    assert_eq!(v["temp"], 21);
    // finalize always returns an object.
    let mut p2 = PartialJSONParser::new();
    p2.feed("[1, 2");
    let v2 = p2.finalize();
    assert_eq!(v2["value"][0], 1);
    assert_eq!(v2["value"][1], 2);
    p2.reset();
    assert_eq!(p2.raw(), "");
}

#[test]
fn buffer_cap_bounded() {
    let mut p = PartialJSONParser::new();
    let huge = "x".repeat(MAX_BUFFER_BYTES + 100);
    p.feed(&huge);
    assert!(p.raw().chars().count() <= MAX_BUFFER_BYTES);
}

#[test]
fn repair_heals_malformed_shapes() {
    let parse = |src: &str| -> Value {
        let r = repair_truncated_json(src, None);
        serde_json::from_str(&r).unwrap_or_else(|e| panic!("unparseable {src:?} -> {r:?}: {e}"))
    };
    assert_eq!(parse(r#"{"a": 1,}"#)["a"], 1);
    assert_eq!(parse(r#"{"a": [1, 2,]}"#)["a"][1], 2);
    assert_eq!(parse(r#"{"a": [1,, 2]}"#)["a"][1], 2);
    assert_eq!(parse("{\"a\": \"line1\nline2\"}")["a"], "line1\nline2");
    assert_eq!(parse("{\"a\": \"tab\there\"}")["a"], "tab\there");
    let v = parse(r#"{"a": "it\'s", "re": "\d+"}"#);
    assert_eq!(v["a"], "it's");
    assert_eq!(v["re"], r"\d+");
    assert_eq!(parse(r#"{"a": "\uZZZZ"}"#)["a"], r"\uZZZZ");
    assert_eq!(parse(r#"{"a": [1, 2}"#)["a"][1], 2);
    assert_eq!(parse(r#"{"a": 1}} extra"#)["a"], 1);
    assert_eq!(parse("\u{feff}{\"a\": 1}")["a"], 1);
    assert_eq!(parse(r#"{"a": [1, 2,}"#)["a"][1], 2);
}

#[test]
fn parser_heals_malformed_input() {
    let mut p = PartialJSONParser::new();
    p.feed(r#"{"a": [1, 2"#);
    p.feed(",]}");
    assert_eq!(p.finalize()["a"][1], 2);

    let mut bom = PartialJSONParser::new();
    bom.feed("\u{feff}{\"a\": 1}");
    assert_eq!(bom.finalize()["a"], 1);
}

#[test]
fn golden_corpus_matches_parse_partial() {
    let raw = include_str!("../../../../../tests/fixtures/partial_json_corpus.json");
    let cases: Vec<Value> = serde_json::from_str(raw).unwrap();
    for case in cases {
        let input = case["input"].as_str().unwrap();
        let expected = &case["expected"];
        let complete = case
            .get("complete")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (value, got_complete) = parse_partial(input, None);
        assert_eq!(&value, expected, "input={input:?}");
        assert_eq!(got_complete, complete, "input={input:?}");
    }
}

#[test]
fn repair_to_object_and_parse_repaired_json() {
    assert_eq!(repair_to_object(r#"{"a": 1 "b": 2}"#).unwrap()["b"], 2);
    assert!(repair_to_object("not json").is_none());
    assert_eq!(
        parse_repaired_json("123 abc").unwrap(),
        serde_json::json!(123)
    );
    assert!(parse_repaired_json("").is_none());
}

#[test]
fn parse_partial_preserves_trailing_spaces_in_open_string() {
    let (v, complete) = parse_partial(r#"{"a": "hello  "#, None);
    assert!(!complete);
    assert_eq!(v["a"], "hello  ");
    let mut p = PartialJSONParser::new();
    p.feed(r#"{"a": "hello  "#);
    p.feed(r#"world"}"#);
    assert_eq!(p.finalize()["a"], "hello  world");
    let (v, complete) = parse_partial("{\"a\": 1}   \n", None);
    assert!(complete);
    assert_eq!(v["a"], 1);
}

#[test]
fn parser_throttle_caches_between_feeds() {
    let mut p = PartialJSONParser::with_min_interval_ms(10_000.0);
    assert_eq!(p.feed(r#"{"a": 1"#)["a"], 1);
    // Second feed inside the interval returns the cached value.
    assert!(p.feed(r#", "b": 2"#).get("b").is_none());
    assert_eq!(p.finalize()["b"], 2);
}

#[test]
fn repair_drops_lone_surrogate_and_keeps_pair() {
    assert_eq!(parse_repaired_json(r#"{"a": "\ud800"}"#).unwrap()["a"], "");
    assert_eq!(
        parse_repaired_json(r#"{"a": "\ud83d\ude00"}"#).unwrap()["a"],
        "\u{1F600}"
    );
}

#[test]
fn py_isspace_info_separators_match_python_scan_and_heal() {
    // Python `str.isspace()` includes U+001C..U+001F; before the fix they
    // entered `in_bare` and corrupted key detection or comma lookahead.
    assert_eq!(
        parse_repaired_json("{\"name\": \"test\", \"args\": {\u{1c}\"x\": 1.25e-"),
        Some(serde_json::json!({"name": "test", "args": {}}))
    );
    assert_eq!(
        parse_repaired_json("{\"a\": [1,; 2,\u{1c} ], \"b\": {\"c\": true, \"d\": null"),
        Some(serde_json::json!({"a": [1, 2], "b": {"c": true, "d": null}}))
    );
    assert_eq!(
        parse_repaired_json("'667E1:\u{1c}\r\n"),
        Some(serde_json::json!("667E1"))
    );
    assert_eq!(
        parse_repaired_json(
            "{\"name\": \"test\", \u{1c}}}\"args\": {\"x\": 1.25e-3, \"y\": [false, tru, nul]}}"
        ),
        Some(serde_json::json!({"name": "test"}))
    );
}

#[test]
fn leading_comma_matches_python_empty_prev_sig_membership() {
    // In Python `prev_sig` starts as `""`, and `"" in "{[,:"` is True:
    // a leading comma at offset 0 sets `malformed` and is dropped by heal.
    assert!(scan_json(",1").4);
    assert_eq!(parse_repaired_json(",0'7"), Some(serde_json::json!(0)));
    assert_eq!(parse_partial(",0'7", None), (serde_json::json!(0), false));
    assert_eq!(
        parse_repaired_json(",\"a\": [.,' 2, 3]"),
        Some(serde_json::json!("a"))
    );
}

static HEAL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn heal_stats_match_python_differential_table() {
    let _guard = HEAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _rec = HealStatsRecorder::enable();
    // Differential expectations from Python `repair_to_object` +
    // `heal_stats()` (one fresh reset per input).
    let cases: &[(&str, &[(&str, i64)])] = &[
        (r#"{"a": 1}"#, &[]),
        (r#"{"a": [1, 2"#, &[]),
        (r#"{'a': 'b', 'c': 'd'}"#, &[("single_quote", 1)]),
        (r#"{"a": 1,, "b": 2,}"#, &[("comma", 1)]),
        (r#"{"a": NaN, "b": NaN}"#, &[("non_finite", 1)]),
        (r#"{"a": True, "b": None}"#, &[("python_literal", 1)]),
        (r#"{"a": "x\dy", "b": "it's"}"#, &[("invalid_escape", 1)]),
        ("{\"a\": \"line1\nline2\ttab\"}", &[("control_char", 1)]),
        (
            "// comment\n{\"a\": 1 /* c */};",
            &[("comment", 1), ("trailing_garbage", 1), ("whitespace", 1)],
        ),
        ("\u{feff}{\"a\": 1}", &[("bom", 1)]),
        ("\u{feff}{\"a\": 1,}", &[("bom", 1), ("comma", 1)]),
        (r#"{"a": "\ud800"}"#, &[("lone_surrogate", 1)]),
        (r#"{"a": 1} trailing"#, &[("trailing_garbage", 1)]),
        (r#"[1 2]"#, &[("missing_comma", 1)]),
    ];
    for (input, expected) in cases {
        reset_heal_stats();
        repair_to_object(input);
        let expected_map: BTreeMap<String, i64> = expected
            .iter()
            .map(|(k, v)| ((*k).to_string(), *v))
            .collect();
        assert_eq!(heal_stats(), expected_map, "input={input:?}");
    }
    reset_heal_stats();
}

#[test]
fn heal_budget_counts_characters_not_utf8_bytes() {
    let _guard = HEAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Healed output `"éé"` is 4 Unicode characters but 8 UTF-8 bytes.
    let mut cats = BTreeSet::new();
    assert_eq!(heal_json_text_with_limit("'éé'", &mut cats, 4), "\"éé\"");
    let mut cats = BTreeSet::new();
    assert_eq!(heal_json_text_with_limit("'éé'", &mut cats, 3), "'éé'");
}

#[test]
fn deep_json_parses_up_to_bounded_limit_and_rejects_deeper() {
    // Default tokio worker stack (2 MiB): both parse and Value drop must
    // stay safe at MAX_JSON_DEPTH for arrays and objects alike.
    let worker = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let at_limit = format!(
                "{}1{}",
                "[".repeat(MAX_JSON_DEPTH),
                "]".repeat(MAX_JSON_DEPTH)
            );
            assert!(parse_repaired_json(&at_limit).is_some());
            assert!(parse_partial(&at_limit, None).1);

            let obj_limit = format!(
                "{}1{}",
                "{\"a\":".repeat(MAX_JSON_DEPTH),
                "}".repeat(MAX_JSON_DEPTH)
            );
            assert!(parse_repaired_json(&obj_limit).is_some());
            assert!(repair_to_object(&obj_limit).is_some());

            let over = format!(
                "{}1{}",
                "[".repeat(MAX_JSON_DEPTH + 1),
                "]".repeat(MAX_JSON_DEPTH + 1)
            );
            assert!(parse_repaired_json(&over).is_none());
            assert!(!parse_partial(&over, None).1);
        })
        .unwrap();
    worker.join().unwrap();

    // Brackets inside strings must not count toward nesting depth.
    let brackets = "{\"s\":\"".to_string() + &"[".repeat(500) + "\"}";
    assert!(parse_repaired_json(&brackets).is_some());
    // Trailing non-whitespace data is rejected like json.loads.
    assert!(from_json_str::<Value>("{\"a\":1} {\"b\":2}").is_err());
}

#[test]
fn repair_to_object_emits_tool_args_repaired_debug_event() {
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing::subscriber::set_default;

    #[derive(Default)]
    struct Capture(Arc<Mutex<Vec<String>>>);
    struct Visitor(Vec<String>);
    impl Visit for Visitor {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.push(format!("{}={value}", field.name()));
        }
        fn record_u64(&mut self, field: &Field, value: u64) {
            self.0.push(format!("{}={value}", field.name()));
        }
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.push(format!("{}={value:?}", field.name()));
        }
    }
    impl tracing::Subscriber for Capture {
        fn register_callsite(
            &self,
            _metadata: &'static tracing::Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            tracing::subscriber::Interest::always()
        }

        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            metadata.level() <= &tracing::Level::DEBUG
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut v = Visitor(Vec::new());
            event.record(&mut v);
            self.0
                .lock()
                .unwrap()
                .push(format!("{} {}", event.metadata().name(), v.0.join(" ")));
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    let events = Arc::new(Mutex::new(Vec::new()));
    {
        let _guard = set_default(Capture(Arc::clone(&events)));
        // AUDIT #803: a callsite's interest is cached at its first
        // fire, and with a single registered dispatcher the evaluation
        // runs against the firing thread's default (tracing-core
        // Rebuilder::JustOne). A parallel test firing this callsite for
        // the first time inside the window after set_default therefore
        // caches Interest::never against its own thread's NoSubscriber.
        // Re-evaluate here, where Capture is the default.
        tracing::callsite::rebuild_interest_cache();
        assert!(repair_to_object("{'é': 1}").is_some());
        assert!(repair_to_object("{\"a\": 1}").is_some());
    }
    let got = events.lock().unwrap();
    assert_eq!(got.len(), 1, "only the healed parse logs: {got:?}");
    assert!(
        got[0].contains("message=tool_args_repaired"),
        "{:?}",
        got[0]
    );
    assert!(got[0].contains("single_quote"), "{:?}", got[0]);
    assert!(
        got[0].contains("chars=8"),
        "8 chars not 9 bytes: {:?}",
        got[0]
    );
}

#[test]
fn heal_stats_overflow_records_once() {
    let _guard = HEAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _rec = HealStatsRecorder::enable();
    reset_heal_stats();
    // Exceed a tiny injected heal budget while accumulating categories.
    let src = r#"{'a': 1, 'b': 2, 'c': 3, 'd': 4}"#;
    let out = heal_json_text_with_limit(src, &mut BTreeSet::new(), 4);
    assert_eq!(out, src, "overflow returns original unhealed text");
    let once = heal_stats();
    assert!(once.contains_key("single_quote"));
    assert!(once.values().all(|&v| v == 1), "recorded once: {once:?}");

    // Non-overflow path with same categories increments each key once more.
    let mut cats = BTreeSet::new();
    heal_json_text(src, &mut cats);
    let twice: BTreeMap<String, i64> = once.keys().map(|k| (k.clone(), 2)).collect();
    assert_eq!(heal_stats(), twice);
    reset_heal_stats();
}
