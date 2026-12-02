use super::*;

const SESSION: &str = "019fb600-0000-7000-8000-000000000001";
const PROMPT_ONLY: &str = "019fb600-0000-7000-8000-000000000002";
const ROLLOUT_ONLY: &str = "019fb600-0000-7000-8000-000000000003";
const OLD_PROMPT_SESSION: &str = "90d7162d-7148-85ca-8d72-515516938b5b";
const EXPECTED: &[(&str, &str)] = &[
    ("user", "prompt only note"),
    ("user", "repeatmarker"),
    ("user", "repeatmarker"),
    ("user", "repeatmarker"),
    ("assistant", "rollout only answer"),
    ("user", "late prompt"),
    ("assistant", "late rollout"),
];

fn json_command(temp: &TempDir, root: &Path, args: &[&str]) -> Value {
    let output = ctx(temp)
        .env("CTX_DATA_ROOT", root)
        .args(args)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    serde_json::from_slice(&output).unwrap()
}

fn prompt(id: &str, second: u64, text: &str) -> Value {
    json!({ "session_id": id, "ts": 1_785_412_800 + second, "text": text })
}

fn message(second: u64, role: &str, text: &str) -> Value {
    json!({
        "timestamp": format!("2026-07-30T12:00:{second:02}Z"),
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": role,
            "content": [{
                "type": if role == "user" { "input_text" } else { "output_text" },
                "text": text
            }]
        }
    })
}

fn append(path: &Path, records: &[Value]) {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    for record in records {
        writeln!(file, "{record}").unwrap();
    }
}

fn rollout(path: &Path, id: &str, text: &str) {
    append(
        path,
        &[
            json!({
                "timestamp": "2026-07-30T12:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": id, "timestamp": "2026-07-30T12:00:00Z",
                    "cwd": "/example", "originator": "codex_cli_rs",
                    "cli_version": "1.0.0", "source": "cli"
                }
            }),
            message(2, "user", text),
            message(4, "assistant", "rollout only answer"),
        ],
    );
}

fn sessions(temp: &TempDir, root: &Path) -> Vec<Value> {
    json_command(temp, root, &["sessions", "--format=json"])["sessions"]
        .as_array()
        .unwrap()
        .clone()
}

fn show(temp: &TempDir, root: &Path, id: &str, extra: &[&str]) -> Value {
    let mut args = vec!["show", "session", id, "--mode=log", "--format=json"];
    args.extend_from_slice(extra);
    json_command(temp, root, &args)
}

fn assert_union(temp: &TempDir, root: &Path) -> (String, Value) {
    let rows = sessions(temp, root);
    assert_eq!(rows.len(), 3, "{rows:?}");
    let find = |native| {
        rows.iter()
            .find(|row| row["provider_session_id"] == native)
            .unwrap()
    };
    let joined = find(SESSION);
    assert_eq!(joined["events"], 7);
    assert_eq!(find(PROMPT_ONLY)["events"], 1);
    assert_eq!(find(ROLLOUT_ONLY)["events"], 2);
    let id = joined["ctx_session_id"].as_str().unwrap();
    let transcript = show(temp, root, id, &[]);
    let events = transcript["events"].as_array().unwrap();
    let prompt_only = find(PROMPT_ONLY)["ctx_session_id"].as_str().unwrap();
    let located = json_command(
        temp,
        root,
        &["locate", "session", prompt_only, "--format=json"],
    );
    assert_eq!(located["ctx_session_id"], prompt_only);
    let atif = json_command(temp, root, &["show", "session", id, "--format=atif"]);
    assert_eq!(
        atif["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| { step["message"].as_str().unwrap() })
            .collect::<Vec<_>>(),
        EXPECTED.iter().map(|(_, text)| *text).collect::<Vec<_>>()
    );
    let listed = json_command(
        temp,
        root,
        &["list", "events", "--session", id, "--format=json"],
    );
    assert_eq!(
        listed["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| {
                assert_eq!(event["ctx_session_id"], id);
                event["ctx_event_id"].as_str().unwrap()
            })
            .collect::<BTreeSet<_>>(),
        events
            .iter()
            .map(|event| event["ctx_event_id"].as_str().unwrap())
            .collect::<BTreeSet<_>>()
    );

    assert_eq!(
        events
            .iter()
            .map(|event| {
                assert_eq!(event["ctx_session_id"], id);
                (
                    event["role"].as_str().unwrap(),
                    event["text"].as_str().unwrap(),
                )
            })
            .collect::<Vec<_>>(),
        EXPECTED
    );
    assert_eq!(
        show(temp, root, id, &["--max-events=2"])["events"],
        json!(events[..2])
    );

    let search = |extra: &[&str]| {
        let mut args = vec![
            "search",
            "repeatmarker",
            "--backend=lexical",
            "--refresh=off",
            "--format=json",
        ];
        args.extend_from_slice(extra);
        json_command(temp, root, &args)["results"]
            .as_array()
            .unwrap()
            .clone()
    };
    let expected_ids = events
        .iter()
        .filter(|event| event["text"] == "repeatmarker")
        .map(|event| event["ctx_event_id"].as_str().unwrap())
        .collect::<BTreeSet<_>>();
    let event_hits = search(&["--session", id]);
    assert_eq!(
        event_hits
            .iter()
            .map(|hit| {
                assert_eq!(hit["ctx_session_id"], id);
                hit["ctx_event_id"].as_str().unwrap()
            })
            .collect::<BTreeSet<_>>(),
        expected_ids
    );
    let session_hits = search(&[]);
    assert_eq!(session_hits.len(), 2);
    assert_eq!(
        session_hits
            .iter()
            .filter(|hit| hit["ctx_session_id"] == id)
            .count(),
        1
    );
    (id.to_owned(), transcript)
}

fn assert_pages(root: &Path, id: &str, expected: &[Value]) {
    let index = ctx_history_index::VerifiedIndex::open_pinned(root.join("search/lexical")).unwrap();
    assert_eq!(index.session_count().unwrap(), 3);
    let id = uuid::Uuid::parse_str(id).unwrap();
    let mut actual = Vec::new();
    let mut cursor = None;
    loop {
        let page = index
            .logical_session_event_page(
                id,
                cursor.as_ref(),
                2,
                ctx_history_index::CoreEventPageBudget {
                    maximum_encoded_core_bytes: 64 * 1024,
                    maximum_content_bytes: 64 * 1024,
                },
            )
            .unwrap();
        actual.extend(page.items.iter().map(|record| record.event_id.to_string()));
        if page.terminal {
            break;
        }
        cursor = Some(page.next_cursor.unwrap());
    }
    assert_eq!(
        actual,
        expected
            .iter()
            .map(|event| event["ctx_event_id"].as_str().unwrap())
            .collect::<Vec<_>>()
    );
}

#[test]
fn codex_dual_source_sessions_preserve_the_event_union_in_both_arrival_orders() {
    for prompt_first in [true, false] {
        let temp = tempdir();
        let data = temp.path().join("data");
        let codex = temp.path().join(".codex");
        let rollouts = codex.join("sessions");
        fs::create_dir_all(&rollouts).unwrap();
        fs::create_dir_all(codex.join("archived_sessions")).unwrap();
        let history = codex.join("history.jsonl");
        let rollout_path = |id| rollouts.join(format!("rollout-2026-07-30T12-00-00-{id}.jsonl"));
        let put_prompts = || {
            append(
                &history,
                &[
                    prompt(SESSION, 1, "prompt only note"),
                    prompt(SESSION, 2, "repeatmarker"),
                    prompt(SESSION, 2, "repeatmarker"),
                    prompt(PROMPT_ONLY, 2, "repeatmarker"),
                ],
            )
        };
        let put_rollouts = || {
            rollout(&rollout_path(SESSION), SESSION, "repeatmarker");
            rollout(
                &rollout_path(ROLLOUT_ONLY),
                ROLLOUT_ONLY,
                "distinct rollout",
            );
        };
        let ingest = || {
            ctx(&temp)
                .env("CTX_DATA_ROOT", &data)
                .args([
                    "import",
                    "--all",
                    "--incremental",
                    "--no-blame",
                    "--no-daemon",
                    "--progress=none",
                ])
                .assert()
                .success();
        };
        if prompt_first {
            put_prompts();
        } else {
            put_rollouts();
        }
        let _daemon = start_offline_source_refresh_daemon(&temp, &data);
        ingest();
        let first = sessions(&temp, &data);
        assert_eq!(first.len(), 2);
        let canonical = first
            .iter()
            .find(|row| row["provider_session_id"] == SESSION)
            .unwrap()["ctx_session_id"]
            .clone();

        if prompt_first {
            put_rollouts();
        } else {
            put_prompts();
        }
        ingest();
        let both = sessions(&temp, &data);
        assert_eq!(both.len(), 3);
        assert_eq!(
            both.iter()
                .find(|row| row["provider_session_id"] == SESSION)
                .unwrap()["events"],
            5
        );
        append(&history, &[prompt(SESSION, 5, "late prompt")]);
        append(
            &rollout_path(SESSION),
            &[message(6, "assistant", "late rollout")],
        );
        ingest();
        let (id, transcript) = assert_union(&temp, &data);
        assert_eq!(canonical, id);
        assert_eq!(
            show(&temp, &data, OLD_PROMPT_SESSION, &[])["events"],
            transcript["events"]
        );
        assert_pages(&data, &id, transcript["events"].as_array().unwrap());
        ingest();
        assert_eq!(assert_union(&temp, &data), (id, transcript));

        let archive = temp.path().join("export");
        let dest = temp.path().join("restored");
        json_command(
            &temp,
            &data,
            &[
                "archive",
                "export",
                "--origin=example-origin",
                "--view=native",
                "--output",
                archive.to_str().unwrap(),
                "--format=json",
            ],
        );
        json_command(
            &temp,
            &data,
            &[
                "archive",
                "verify",
                archive.to_str().unwrap(),
                "--format=json",
            ],
        );
        let restore = || {
            json_command(
                &temp,
                &dest,
                &[
                    "archive",
                    "restore",
                    archive.to_str().unwrap(),
                    "--format=json",
                ],
            )
        };
        restore();
        let restored = assert_union(&temp, &dest);
        restore();
        assert_eq!(assert_union(&temp, &dest), restored);

        let peer = temp.path().join("peer-export");
        json_command(
            &temp,
            &data,
            &[
                "archive",
                "export",
                "--origin=peer-origin",
                "--view=native",
                "--output",
                peer.to_str().unwrap(),
                "--format=json",
            ],
        );
        json_command(
            &temp,
            &dest,
            &[
                "archive",
                "restore",
                peer.to_str().unwrap(),
                "--format=json",
            ],
        );
        let rows = sessions(&temp, &dest);
        assert_eq!(rows.len(), 6);
        let matches = rows
            .iter()
            .filter(|row| row["provider_session_id"] == SESSION)
            .collect::<Vec<_>>();
        assert_eq!(matches.len(), 2);
        assert_ne!(matches[0]["ctx_session_id"], matches[1]["ctx_session_id"]);
        assert!(matches.iter().all(|row| row["events"] == 7));

        // This timestamp predates an earlier physical prompt. The merged
        // order must still keep the two prompts in source order.
        append(&history, &[prompt(SESSION, 3, "backdated prompt")]);
        ingest();
        let ordered = show(&temp, &data, canonical.as_str().unwrap(), &[]);
        let tail = ordered["events"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .take(3)
            .map(|record| record["text"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(tail, ["late rollout", "backdated prompt", "late prompt"]);
    }
}
