mod decision_http {
    use super::*;
    use serde_json::{Value, json};
    type Log = Arc<std::sync::Mutex<Vec<Vec<u8>>>>;

    async fn fixture(tmp: &TempDir) -> (GatewayHandle, Log, JoinHandle<()>) {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = upstream.local_addr().unwrap();
        let log = Log::default();
        let requests = log.clone();
        let task = tokio::spawn(async move {
            loop {
                let (mut socket, _) = upstream.accept().await.unwrap();
                let req = read_http_request(&mut socket).await.unwrap().unwrap();
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(body["model"], "fixture");
                assert_eq!(body["provider"]["data_collection"], "deny");
                assert_eq!(body["provider"]["zdr"], true);
                assert!(!req.headers.contains_key("x-agd-session-key"));
                let questions: Vec<[String; 2]> =
                    serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
                let mut model = "fixture";
                let mut answers: Vec<Option<bool>> = questions
                    .iter()
                    .map(|q| match q[1].as_str() {
                        "unknown" | "uncertain" => None,
                        "wrong model" => {
                            model = "other";
                            Some(true)
                        }
                        "requested" | "late" => Some(true),
                        text if text.starts_with("Queue ") => {
                            let id: usize =
                                text.split_whitespace().last().unwrap().parse().unwrap();
                            Some(text.starts_with("Queue Amber ") ^ (id >= 1000))
                        }
                        _ => Some(false),
                    })
                    .collect();
                if questions[0][1] == "malformed" {
                    answers.pop();
                }
                requests.lock().unwrap().push(req.body.to_vec());
                let response = json!({"model":model,"choices":[{"finish_reason":"stop",
                "message":{"role":"assistant","content":json!(answers).to_string()}}],
                "usage":{"prompt_tokens":42,"completion_tokens":4,
                    "prompt_tokens_details":{"cached_tokens":5},
                    "completion_tokens_details":{"reasoning_tokens":2}}})
                .to_string();
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    response.len()
                );
                socket.write_all(headers.as_bytes()).await.unwrap();
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (gateway(tmp, addr, "fixture").await, log, task)
    }

    async fn gateway(tmp: &TempDir, addr: SocketAddr, model: &str) -> GatewayHandle {
        let mut verifier = TokenVerifier::new();
        verifier.add_api_key("key-a", "tenant-a");
        verifier.add_api_key("key-b", "tenant-b");
        let config = GatewayConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: tmp.path().join("data"),
            uds_dir: tmp.path().join("uds"),
            upstream_openai: crate::openai_proxy::UpstreamOpenAiConfig {
                endpoint_url: Some(format!("http://{addr}/v1/chat/completions")),
                default_model: model.into(),
                allow_loopback: true,
                ..Default::default()
            },
            ..GatewayConfig::default()
        };
        spawn_gateway(config, verifier).await.unwrap()
    }

    const AUTH: [(&str, &str); 3] = [
        ("X-Api-Key", "key-a"),
        ("X-Agd-Zk-Cache", "true"),
        ("X-Agd-Session-Key", "client-session-key-123"),
    ];

    fn sample() -> Value {
        json!({"model":"fixture","scope":"internal","subject":"case-7","allow_provider":["email","parcel","noise"],
        "inputs":{"pending":true,
            "email":{"source":"inbox","revision":"1","criterion":"Buyer requested review","text":"requested"},
            "parcel":{"source":"carrier","revision":"1","criterion":"Delivery delayed","text":"on time"},
            "noise":{"source":"survey","revision":"1","criterion":"Unrelated","text":"private detail"}},
        "goals":{"review":"pending ? (email ? Bool(true) : parcel) : Bool(false)"}})
    }

    async fn post(addr: SocketAddr, body: &Value, headers: &[(&str, &str)], code: u16) -> Value {
        let (status, response) = http_call_with_headers(
            addr,
            "POST",
            "/v1/decisions",
            headers,
            Some(&serde_json::to_vec(body).unwrap()),
        )
        .await;
        assert_eq!(status, code, "{}", String::from_utf8_lossy(&response));
        serde_json::from_slice(&response).unwrap()
    }

    #[tokio::test]
    async fn decision_documented_preview_and_local_answer() {
        let tmp = TempDir::new().unwrap();
        let (handle, log, task) = fixture(&tmp).await;
        let mut examples = include_str!("../../DECISIONS.md")
            .split("```json")
            .skip(1)
            .map(|s| serde_json::from_str::<Value>(s.split("```").next().unwrap()).unwrap());
        let mut input = examples.next().unwrap();
        let expected = examples.next().unwrap();
        assert_eq!(
            post(handle.local_addr, &input, &AUTH[..1], 200).await,
            expected
        );
        input["inputs"]["pending"] = json!(false);
        input["allow_provider"] = json!(["email", "parcel"]);
        let closed = post(handle.local_addr, &input, &AUTH[..1], 200).await;
        assert_eq!(
            closed["goals"]["review"],
            json!({"value":false,"grounds":[["pending"]]})
        );
        let preview = chat_post(
            handle.local_addr,
            &examples.next().unwrap(),
            &[AUTH[0], ("X-Agd-Concepts", "preview")],
            200,
        )
        .await;
        assert_eq!(preview["expression"], "a?Bool(true):b");
        assert_eq!(preview["criterion"], "Is this ticket urgent?");
        assert!(log.lock().unwrap().is_empty());
        handle.shutdown().await;
        task.abort();
    }

    #[tokio::test]
    async fn decision_replay_against_eager_batches() {
        let tmp = TempDir::new().unwrap();
        let (handle, log, task) = fixture(&tmp).await;
        let addr = handle.local_addr;
        let mut r = sample();
        r["allow_provider"] = json!([]);
        let preview = post(addr, &r, &AUTH, 200).await;
        assert_eq!(
            preview["slots"],
            json!(["email", "noise", "parcel", "pending"])
        );
        assert_eq!(preview["required"]["email"]["worlds"], json!([8, 9]));
        assert_eq!(preview["required"]["parcel"]["worlds"], json!([8, 12]));
        assert!(preview["goals"]["review"].is_null());
        assert!(log.lock().unwrap().is_empty());
        r["allow_provider"] = json!(["email", "parcel", "noise"]);
        let mut trace = vec![r.clone()];
        r["inputs"]["parcel"]["revision"] = json!("2");
        r["inputs"]["parcel"]["text"] = json!("late");
        trace.push(r.clone());
        r["inputs"]["pending"] = json!(false);
        trace.push(r.clone());
        r["inputs"]["pending"] = json!(true);
        r["inputs"]["email"]["text"] = json!("withdrawn");
        trace.push(r.clone());
        r["goals"]["review"] = json!("parcel ? Bool(false) : Bool(true)");
        trace.push(r.clone());
        let mut results = vec![];
        for (i, input) in trace.iter().enumerate() {
            let receipt = post(addr, input, &AUTH, 200).await;
            results.push(receipt["goals"]["review"]["value"].clone());
            if i == 0 {
                assert_eq!(
                    receipt["goals"]["review"]["grounds"],
                    json!([["email", "pending"]])
                );
            }
            if i == 1 {
                assert_eq!(receipt["reused"], json!(["email"]));
            }
            if i == 4 {
                assert_eq!(receipt["reused"], json!(["email", "parcel"]));
            }
            let sent = if i == 0 || i == 3 {
                json!(["email", "parcel"])
            } else {
                json!([])
            };
            assert_eq!(receipt["sent"], sent);
        }
        let summary = handle.state.zdr_meter.summarize("tenant-a");
        assert_eq!(
            (
                summary.prompt_tokens,
                summary.completion_tokens,
                summary.zero_token_hits
            ),
            (84, 8, 3)
        );
        let residual = std::mem::take(&mut *log.lock().unwrap());
        assert_eq!(residual.len(), 2);
        for bytes in &residual {
            let wire = std::str::from_utf8(bytes).unwrap();
            for hidden in [
                "case-7",
                "private detail",
                "inbox",
                "pending",
                "internal",
                "carrier",
            ] {
                assert!(!wire.contains(hidden));
            }
        }
        // Policy only. Keep the same goals and disable session reuse.
        for (i, input) in trace.iter().enumerate() {
            let planned = post(addr, input, &AUTH[..1], 200).await;
            assert_eq!(planned["goals"]["review"]["value"], results[i]);
        }
        let planned = std::mem::take(&mut *log.lock().unwrap());
        assert_eq!(planned.len(), 4);
        // Demand every record and check the same goal, with and without reuse.
        for (i, input) in trace.iter_mut().enumerate() {
            for name in ["email", "parcel", "noise"] {
                input["goals"][name] = json!(name);
            }
            let full = post(addr, input, &AUTH[..1], 200).await;
            assert_eq!(full["sent"], json!(["email", "noise", "parcel"]));
            assert_eq!(full["goals"]["review"]["value"], results[i]);
        }
        assert_eq!(json!(results), json!([true, true, false, true, false]));
        let eager = std::mem::take(&mut *log.lock().unwrap());
        assert_eq!(eager.len(), 5);
        let mut fresh = AUTH;
        fresh[2].1 = "another-session-key";
        for (i, input) in trace.iter().enumerate() {
            let full = post(addr, input, &fresh, 200).await;
            assert_eq!(full["goals"]["review"]["value"], results[i]);
        }
        let cached = std::mem::take(&mut *log.lock().unwrap());
        assert_eq!(cached.len(), 3);
        let size = |batches: &[Vec<u8>]| batches.iter().map(Vec::len).sum::<usize>();
        for (label, batches, count) in [
            ("eager", &eager, 15),
            ("policy", &planned, 7),
            ("reuse", &cached, 5),
            ("both", &residual, 4),
        ] {
            let records: usize = batches
                .iter()
                .map(|bytes| {
                    let payload: Value = serde_json::from_slice(bytes).unwrap();
                    serde_json::from_str::<Vec<[String; 2]>>(
                        payload["messages"][1]["content"].as_str().unwrap(),
                    )
                    .unwrap()
                    .len()
                })
                .sum();
            assert_eq!(records, count);
            eprintln!(
                "{label} {} calls, {records} records, {} bytes",
                batches.len(),
                size(batches)
            );
        }
        assert!(size(&residual) < size(&planned) && size(&residual) < size(&cached));
        handle.shutdown().await;
        task.abort();
    }
    #[tokio::test]
    async fn decision_scope_changes_and_parallel_reuse() {
        let tmp = TempDir::new().unwrap();
        let (handle, log, task) = fixture(&tmp).await;
        let addr = handle.local_addr;
        let mut r = sample();
        let (a, b) = tokio::join!(post(addr, &r, &AUTH, 200), post(addr, &r, &AUTH, 200));
        assert_eq!(a["goals"], b["goals"]);
        assert_eq!(log.lock().unwrap().len(), 1);
        r["allow_provider"] = json!([]);
        for key in ["scope", "subject"] {
            let mut changed = r.clone();
            changed[key] = json!("changed");
            assert_eq!(post(addr, &changed, &AUTH, 200).await["reused"], json!([]));
        }
        for key in ["revision", "source", "criterion", "text"] {
            let mut changed = r.clone();
            changed["inputs"]["email"][key] = json!("changed");
            let preview = post(addr, &changed, &AUTH, 200).await;
            assert_eq!(preview["reused"], json!(["parcel"]));
            assert_eq!(preview["required"]["email"]["goal"], "review");
            if key == "revision" {
                changed["allow_provider"] = json!(["email"]);
                assert_eq!(
                    post(addr, &changed, &AUTH, 200).await["sent"],
                    json!(["email"])
                );
            }
        }
        for (i, key) in [(0, "key-b"), (2, "another-session-key")] {
            let mut headers = AUTH;
            headers[i].1 = key;
            assert_eq!(post(addr, &r, &headers, 200).await["reused"], json!([]));
        }
        assert_eq!(post(addr, &r, &AUTH[..1], 200).await["reused"], json!([]));
        assert_eq!(
            post(addr, &r, &AUTH, 200).await["reused"],
            json!(["email", "parcel"])
        );
        handle.state.decisions.purge_tenant("tenant-a");
        r["allow_provider"] = json!(["email"]);
        let broadened = post(addr, &r, &AUTH, 200).await;
        assert_eq!(broadened["sent"], json!([]));
        assert_eq!(broadened["required"].as_object().unwrap().len(), 2);
        assert_eq!(post(addr, &r, &AUTH, 200).await["reused"], json!([]));
        assert_eq!(log.lock().unwrap().len(), 2);
        handle.shutdown().await;
        task.abort();
    }

    #[tokio::test]
    async fn decision_denials_and_partial_responses_do_not_seed_reuse() {
        let tmp = TempDir::new().unwrap();
        let (handle, log, task) = fixture(&tmp).await;
        let addr = handle.local_addr;
        let mut r = sample();
        post(addr, &r, &[], 401).await;
        post(addr, &r, &AUTH[..2], 400).await;
        post(addr, &r, &[AUTH[0], ("X-Agd-Max-Usd", "0")], 402).await;
        r["goals"]["review"] = json!("missing");
        post(addr, &r, &AUTH, 400).await;
        let duplicate = serde_json::to_string(&sample())
            .unwrap()
            .replace("\"pending\":true", "\"pending\":false,\"pending\":true");
        assert_eq!(
            http_call_with_headers(
                addr,
                "POST",
                "/v1/decisions",
                &AUTH,
                Some(duplicate.as_bytes())
            )
            .await
            .0,
            400
        );
        assert!(log.lock().unwrap().is_empty());
        let mut r = sample();
        for bad in ["malformed", "wrong model"] {
            r["inputs"]["email"]["text"] = json!(bad);
            post(addr, &r, &AUTH, 502).await;
        }
        r["inputs"]["email"]["text"] = json!("unknown");
        let open = post(addr, &r, &AUTH, 200).await;
        assert_eq!(open["abstained"], json!(["email"]));
        assert_eq!(open["evidence"], json!({"pending":true,"parcel":false}));
        assert!(open["goals"]["review"].is_null());
        assert_eq!(
            post(addr, &sample(), &AUTH, 200).await["sent"],
            json!(["email", "parcel"])
        );
        assert_eq!(
            handle.state.zdr_meter.summarize("tenant-a").prompt_tokens,
            4 * 42
        );
        handle.shutdown().await;
        task.abort();
    }

    /// Replay the optional sibling research archive through the real HTTP boundary.
    #[tokio::test]
    #[ignore = "requires AESSENCE_ARCHIVE pointing to the study 265 checkout"]
    async fn decision_flash_archive() {
        let root = PathBuf::from(std::env::var("AESSENCE_ARCHIVE").unwrap());
        let read = |file: &str| {
            std::fs::read_to_string(root.join(file))
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect::<Vec<_>>()
        };
        let cases = read("scripts/residual/cases.jsonl");
        let archive = read("plans/265-results/flash.jsonl");
        let model = archive[0]["model"].as_str().unwrap();
        let mut rows: Vec<_> = archive.iter().filter(|r| r["arm"] == "scoped").collect();
        assert_eq!((cases.len(), rows.len()), (12, 72));
        // Parallel capture interleaves cases. Preserve the sequence within each file.
        rows.sort_by_key(|row| cases.iter().position(|c| c[0] == row["case"]).unwrap());
        let calls: Vec<Value> = rows
            .iter()
            .filter(|r| !r["call"].is_null())
            .map(|r| (*r).clone())
            .collect();
        assert_eq!(calls.len(), 38);
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tmp = TempDir::new().unwrap();
        let handle = gateway(&tmp, upstream.local_addr().unwrap(), model).await;
        let provider = tokio::spawn(async move {
            for row in calls {
                let (mut socket, _) = upstream.accept().await.unwrap();
                let req = read_http_request(&mut socket).await.unwrap().unwrap();
                let mut payload: Value = serde_json::from_slice(&req.body).unwrap();
                // Only the gateway's privacy preferences differ from direct classification.
                assert_eq!(
                    payload.as_object_mut().unwrap().remove("provider"),
                    Some(json!({"data_collection":"deny","zdr":true}))
                );
                let bytes = serde_json::to_vec(&payload).unwrap();
                let call = &row["call"];
                assert_eq!(call["request_bytes"], bytes.len());
                assert_eq!(
                    call["request_digest"],
                    json!(aessence::digest::blake3_hash(&[&bytes]))
                );
                // The original strict decoder rejected null entries. Rebuild the
                // assistant envelope around saved content and preserve truncations.
                if call["valid_envelope"] != true {
                    assert!(
                        call["finish"] == "length"
                            || row["text"].as_str().unwrap().contains("null")
                    );
                }
                let response=json!({"model":call["served_model"],
                    "choices":[{"finish_reason":call["finish"],"message":{"role":"assistant","content":row["text"]}}],
                    "usage":{"prompt_tokens":call["usage"]["input"],"completion_tokens":call["usage"]["output"],
                        "prompt_tokens_details":{"cached_tokens":call["usage"]["cached"]},
                        "completion_tokens_details":{"reasoning_tokens":call["usage"]["reasoning"]}}}).to_string();
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    response.len()
                );
                socket.write_all(headers.as_bytes()).await.unwrap();
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let (mut correct, mut open, mut rejected) = (0, 0, 0);
        let mut reasoning = 0;
        for (i, row) in rows.iter().enumerate() {
            let case = &cases[i / 6];
            assert_eq!(case[0], row["case"]);
            let step = i % 6;
            let mut inputs = json!({});
            for (j, name) in ["a", "b", "c"].iter().enumerate() {
                let k = 1 + 4 * j;
                let rev = if step >= 4 {
                    2
                } else {
                    usize::from((j == 1 && step >= 1) || (j == 0 && step >= 3))
                };
                let flip = if step >= 4 { j == 2 } else { rev == 1 };
                let text = case[k + 1 + usize::from(flip)].as_str().unwrap();
                let prefix = if step >= 4 { "Latest update: " } else { "" };
                inputs[name] = json!({"source":name,"revision":rev.to_string(),"criterion":case[k],"text":format!("{prefix}{text}")});
            }
            let goals = if step < 2 {
                json!({"g0":"c ? Bool(false) : (a ? Bool(true) : b)"})
            } else {
                json!({"g0":"c ? Bool(false) : a","g1":"c ? Bool(false) : (a ? Bool(false) : b)"})
            };
            let request = json!({"model":model,"scope":"study-265","subject":case[0],"inputs":inputs,"goals":goals,"allow_provider":["a","b","c"]});
            let truncated = row["call"]["finish"] == "length";
            let receipt = post(
                handle.local_addr,
                &request,
                &AUTH,
                if truncated { 502 } else { 200 },
            )
            .await;
            if truncated {
                rejected += 1;
                continue;
            }
            if row["call"].is_null() {
                assert!(receipt["usage"].is_null());
            } else {
                assert_eq!(receipt["usage"]["totals_reported"], true);
                assert_eq!(receipt["usage"]["cache_reported"], true);
                assert_eq!(
                    receipt["usage"]["reasoning_tokens"],
                    row["call"]["usage"]["reasoning"]
                );
                reasoning += receipt["usage"]["reasoning_tokens"].as_u64().unwrap();
            }
            assert_eq!(receipt["sent"].as_array().unwrap().len(), row["fields"]);
            let answers: Vec<_> = receipt["goals"]
                .as_object()
                .unwrap()
                .values()
                .map(|g| g["value"].clone())
                .collect();
            assert_eq!(answers.len(), row["expected"].as_array().unwrap().len());
            for (j, answer) in answers.iter().enumerate() {
                if !answer.is_null() {
                    assert_eq!(answer, &row["expected"][j]);
                }
            }
            if answers.iter().any(Value::is_null) {
                open += 1;
                continue;
            }
            assert_eq!(json!(answers), row["expected"]);
            correct += 1;
        }
        tokio::time::timeout(Duration::from_secs(2), provider)
            .await
            .unwrap()
            .unwrap();
        let meter = handle.state.zdr_meter.summarize("tenant-a");
        assert_eq!((meter.prompt_tokens, meter.completion_tokens), (4995, 5651));
        assert_eq!(reasoning, 4832);
        eprintln!("{correct} correct, {open} open, {rejected} rejected");
        assert_eq!((correct, open, rejected), (69, 2, 1));
        handle.shutdown().await;
    }

    fn chat_request(text: &str) -> Value {
        json!({"model":"fixture","messages":[{"role":"user","content":text}],"temperature":0.0})
    }

    async fn chat_post(
        addr: SocketAddr,
        body: &Value,
        headers: &[(&str, &str)],
        code: u16,
    ) -> Value {
        let (status, response) = http_call_with_headers(
            addr,
            "POST",
            "/v1/chat/completions",
            headers,
            Some(&serde_json::to_vec(body).unwrap()),
        )
        .await;
        assert_eq!(status, code, "{}", String::from_utf8_lossy(&response));
        serde_json::from_slice(&response).unwrap()
    }

    #[tokio::test]
    async fn decision_chat_reuses_the_record_across_changed_positions_and_questions() {
        let tmp = TempDir::new().unwrap();
        let (handle, log, task) = fixture(&tmp).await;
        let addr = handle.local_addr;
        let preview = [AUTH[0], AUTH[1], AUTH[2], ("X-Agd-Concepts", "preview")];
        let run = [AUTH[0], AUTH[1], AUTH[2], ("X-Agd-Concepts", "auto")];
        let first = chat_request("Are any of these tickets urgent?\n- requested\n- on time");
        let p = chat_post(addr, &first, &preview, 200).await;
        assert_eq!(p["criterion"], "Is this ticket urgent?");
        assert_eq!(p["positions"], json!(["a", "b"]));
        assert_eq!(p["required"]["b"]["worlds"], json!([0, 2]));
        assert!(log.lock().unwrap().is_empty());
        let reply = chat_post(addr, &first, &run, 200).await;
        assert_eq!(reply["object"], "chat.completion");
        assert_eq!(reply["choices"][0]["message"]["content"], "Yes");
        assert_eq!(reply["usage"]["total_tokens"], 46);
        let all = chat_request("Are all of these tickets urgent?\n- on time\n- never transmitted");
        let reply = chat_post(addr, &all, &run, 200).await;
        assert_eq!(reply["choices"][0]["message"]["content"], "No");
        assert_eq!(reply["usage"]["total_tokens"], 0);
        let two = chat_request(
            "Are at least 2 of these tickets urgent?\n- never transmitted\n- requested\n- requested",
        );
        let p = chat_post(addr, &two, &preview, 200).await;
        assert_eq!(p["positions"], json!(["a", "b", "b"]));
        assert_eq!(p["goals"]["answer"]["grounds"], json!([["b"]]));
        assert_eq!(
            handle.state.zdr_meter.summarize("tenant-a").zero_token_hits,
            1
        );
        assert_eq!(p["reused"], json!(["b"]));
        let reply = chat_post(addr, &two, &run, 200).await;
        assert_eq!(reply["choices"][0]["message"]["content"], "Yes");
        assert_eq!(log.lock().unwrap().len(), 1);
        let change =
            chat_request("Are at least 2 of these tickets urgent?\n- on time\n- late\n- requested");
        let reply = chat_post(addr, &change, &run, 200).await;
        assert_eq!(reply["choices"][0]["message"]["content"], "Yes");
        let payload: Value = serde_json::from_slice(&log.lock().unwrap()[1]).unwrap();
        let pairs: Value =
            serde_json::from_str(payload["messages"][1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(pairs, json!([["Is this ticket urgent?", "late"]]));
        for prompt in [
            "Is this ticket resolved?\nlate",
            "Is this email urgent?\nlate",
            "Is this ticket urgent?\nLate",
        ] {
            let p = chat_post(addr, &chat_request(prompt), &preview, 200).await;
            assert_eq!(p["reused"], json!([]));
        }
        let single = chat_request("Is this ticket urgent?\nlate");
        assert_eq!(
            chat_post(addr, &single, &preview, 200).await["reused"],
            json!(["a"])
        );
        let no_cache = [AUTH[0], ("X-Agd-Concepts", "preview")];
        assert_eq!(
            chat_post(addr, &single, &no_cache, 200).await["reused"],
            json!([])
        );
        let partial = chat_request("Does this ticket mention an outage?\nunknown");
        let reply = chat_post(addr, &partial, &run, 200).await;
        assert_eq!(reply["choices"][0]["message"]["content"], "Unknown");
        assert_eq!(
            chat_post(addr, &partial, &preview, 200).await["reused"],
            json!([])
        );
        let bad = chat_request("Does this ticket mention an outage?\nmalformed");
        chat_post(addr, &bad, &run, 502).await;
        assert_eq!(log.lock().unwrap().len(), 4);
        handle.shutdown().await;
        task.abort();
    }

    #[tokio::test]
    async fn decision_chat_exact_text_and_rejection_are_local() {
        let tmp = TempDir::new().unwrap();
        let (handle, log, task) = fixture(&tmp).await;
        let addr = handle.local_addr;
        let run = [AUTH[0], ("X-Agd-Concepts", "only")];
        for (predicate, want) in [
            ("any of", "Yes"),
            ("all of", "No"),
            ("at least 2 of", "Yes"),
        ] {
            let question = format!(
                "Do {predicate} these reports contain the exact text \"E42\"?\n\n- error E42\n- e42\n- error E42"
            );
            let reply = chat_post(addr, &chat_request(&question), &run, 200).await;
            assert_eq!(reply["choices"][0]["message"]["content"], want);
        }
        for question in [
            "Are all these reviews identical?\n- a\n- b",
            "Are any of these tickets urgent?\n- a\nAlso tell me why",
            "Are any of these tickets urgent? Explain?\n- a",
            "Is this review positive?\n- a\n- b",
            "Do any of these emails mention each other?\n- a\n- b",
        ] {
            chat_post(addr, &chat_request(question), &run, 400).await;
        }
        let simple = chat_request("Is this review positive?\nGreat.");
        for path in ["/v1/messages", "/v1/responses", "/v1/decisions"] {
            let (code, _) = http_call_with_headers(
                addr,
                "POST",
                path,
                &[AUTH[0], ("X-Agd-Concepts", "preview")],
                Some(&serde_json::to_vec(&simple).unwrap()),
            )
            .await;
            assert_eq!(code, 400);
        }
        for (k, v) in [
            ("stream", json!(true)),
            ("temperature", json!(1)),
            ("model", json!("other")),
            ("tools", json!([])),
            ("n", json!(2)),
            ("response_format", json!({"type":"json_object"})),
        ] {
            let mut r = simple.clone();
            r[k] = v;
            chat_post(addr, &r, &run, 400).await;
        }
        let mut history = simple.clone();
        history["messages"]
            .as_array_mut()
            .unwrap()
            .insert(0, json!({"role":"system","content":"Only explain."}));
        chat_post(addr, &history, &run, 400).await;
        chat_post(addr, &simple, &[run[1]], 401).await;
        chat_post(
            addr,
            &simple,
            &[run[0], run[1], ("X-Agd-Max-Usd", "0")],
            402,
        )
        .await;
        assert!(log.lock().unwrap().is_empty());
        handle.shutdown().await;
        task.abort();
    }

    #[tokio::test]
    async fn decision_chat_replay_against_ordinary_chat() {
        let tmp = TempDir::new().unwrap();
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let handle = gateway(&tmp, upstream.local_addr().unwrap(), "fixture").await;
        let addr = handle.local_addr;
        let records = [
            "Production checkout is down for all users. Please escalate immediately.",
            "Could you update my invoice address at your convenience?",
            "No rush, please send me a copy of the January invoice.",
            "A critical delivery is blocked and must be released immediately.",
            "If possible, could we change the font in the weekly newsletter?",
        ];
        let trace = [
            ("any", &[0, 1, 2][..], "Yes"),
            ("all", &[2, 0, 3], "No"),
            ("any", &[4, 0], "Yes"),
            ("at least 2", &[2, 0, 3], "Yes"),
            ("all", &[3, 0], "Yes"),
            ("any", &[4, 2], "No"),
            ("at least 2", &[4, 1, 0], "No"),
        ];
        let cases: Vec<_> = trace
            .iter()
            .map(|(quantifier, rows, expected)| {
                let mut s = format!("Are {quantifier} of these tickets urgent?");
                for &i in *rows {
                    s.push_str("\n- ");
                    s.push_str(records[i]);
                }
                (s, *expected)
            })
            .collect();
        let direct = cases.clone();
        let log = Log::default();
        let requests = log.clone();
        let provider = tokio::spawn(async move {
            loop {
                let (mut socket, _) = upstream.accept().await.unwrap();
                let req = read_http_request(&mut socket).await.unwrap().unwrap();
                let payload: Value = serde_json::from_slice(&req.body).unwrap();
                let messages = payload["messages"].as_array().unwrap();
                let text = messages.last().unwrap()["content"].as_str().unwrap();
                let content = if text.starts_with('[') {
                    let pairs: Vec<[String; 2]> = serde_json::from_str(text).unwrap();
                    let labels: Vec<_> = pairs
                        .iter()
                        .map(|[question, record]| {
                            assert_eq!(question, "Is this ticket urgent?");
                            assert!(records.contains(&record.as_str()));
                            record == records[0] || record == records[3]
                        })
                        .collect();
                    json!(labels).to_string()
                } else if text == "Summarize my tickets." {
                    "ordinary reply".to_owned()
                } else {
                    direct
                        .iter()
                        .find(|(prompt, _)| prompt == text)
                        .unwrap()
                        .1
                        .to_owned()
                };
                requests.lock().unwrap().push(req.body);
                let response = crate::openai_proxy::build_openai_completion_json(
                    "fixture", "fixture", &content, 42, 4, "stop",
                )
                .to_string();
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    response.len()
                );
                socket.write_all(headers.as_bytes()).await.unwrap();
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let run = [AUTH[0], AUTH[1], AUTH[2], ("X-Agd-Concepts", "auto")];
        let mut totals = vec![];
        for headers in [&AUTH[..], &run[..]] {
            for (prompt, expected) in &cases {
                let answer = chat_post(addr, &chat_request(prompt), headers, 200).await;
                assert_eq!(answer["choices"][0]["message"]["content"], *expected);
            }
            let bodies = std::mem::take(&mut *log.lock().unwrap());
            totals.push((
                bodies.len(),
                bodies[0].len(),
                bodies.iter().map(Vec::len).sum::<usize>(),
            ));
        }
        eprintln!(
            "chat (calls, first bytes, total bytes) ordinary {:?}, extracted {:?}",
            totals[0], totals[1]
        );
        assert_eq!((totals[0].0, totals[1].0), (7, 3));
        assert!(totals[1].2 < totals[0].2);
        // Unsupported text falls through with every byte of the user's message.
        let fallback = chat_post(addr, &chat_request("Summarize my tickets."), &run, 200).await;
        assert_eq!(
            fallback["choices"][0]["message"]["content"],
            "ordinary reply"
        );
        assert_eq!(log.lock().unwrap().len(), 1);
        handle.shutdown().await;
        provider.abort();
    }
    fn tickets(n: usize, hit: Option<usize>) -> Value {
        let mut question = String::from("Are any of these tickets urgent?");
        for i in 0..n {
            if hit == Some(i) {
                question.push_str("\n- requested");
            } else {
                question.push_str(&format!(
                    "\n- Ticket {i}. Please send another copy of the receipt when convenient."
                ));
            }
        }
        chat_request(&question)
    }

    #[tokio::test]
    async fn decision_wide_batches_measure_early_and_late_answers() {
        let tmp = TempDir::new().unwrap();
        let (handle, log, task) = fixture(&tmp).await;
        let addr = handle.local_addr;
        let ordinary = [AUTH[0], ("X-Agd-Concepts", "only")];
        let adaptive = [ordinary[0], ordinary[1], ("X-Agd-Concept-Batch", "4")];
        let preview = [ordinary[0], ("X-Agd-Concepts", "preview"), adaptive[2]];
        let p = chat_post(addr, &tickets(32, None), &preview, 200).await;
        assert!(p["expression"].is_null());
        assert_eq!(p["required"].as_object().unwrap().len(), 32);
        assert_eq!(p["required"]["z6"]["worlds"], json!([0, 2147483648u64]));
        assert_eq!(p["first_batch"], json!(["a", "b", "c", "d"]));
        chat_post(addr, &tickets(33, None), &adaptive, 400).await;
        for size in ["33", "0", "invalid"] {
            chat_post(
                addr,
                &tickets(32, None),
                &[ordinary[0], ordinary[1], ("X-Agd-Concept-Batch", size)],
                400,
            )
            .await;
        }
        chat_post(addr, &tickets(32, None), &[ordinary[0], adaptive[2]], 400).await;
        assert!(log.lock().unwrap().is_empty());
        for hit in [Some(0), Some(31), None] {
            let input = tickets(32, hit);
            let mut traffic = Vec::new();
            for headers in [&ordinary[..], &adaptive[..]] {
                let response = chat_post(addr, &input, headers, 200).await;
                let expected = if hit.is_some() { "Yes" } else { "No" };
                assert_eq!(response["choices"][0]["message"]["content"], expected);
                let bodies = std::mem::take(&mut *log.lock().unwrap());
                assert_eq!(response["usage"]["prompt_tokens"], 42 * bodies.len());
                assert_eq!(response["usage"]["completion_tokens"], 4 * bodies.len());
                assert_eq!(
                    response["usage"]["completion_tokens_details"]["reasoning_tokens"],
                    2 * bodies.len()
                );
                assert_eq!(
                    response["usage"]["prompt_tokens_details"]["cached_tokens"],
                    5 * bodies.len()
                );
                assert_eq!(response["usage"]["total_tokens"], 46 * bodies.len());
                let mut records = Vec::new();
                for b in &bodies {
                    let body: Value = serde_json::from_slice(b).unwrap();
                    let pairs: Vec<[String; 2]> =
                        serde_json::from_str(body["messages"][1]["content"].as_str().unwrap())
                            .unwrap();
                    records.extend(pairs);
                }
                let stats = (
                    bodies.len(),
                    records.len(),
                    bodies.iter().map(Vec::len).sum::<usize>(),
                );
                records.sort_unstable();
                records.dedup();
                assert_eq!(records.len(), stats.1);
                traffic.push(stats);
            }
            eprintln!(
                "ticket hit {hit:?} (calls, records, bytes) one round {:?}, groups of four {:?}",
                traffic[0], traffic[1]
            );
            assert_eq!((traffic[0].0, traffic[0].1), (1, 32));
            if hit == Some(0) {
                assert_eq!((traffic[1].0, traffic[1].1), (1, 4));
                assert!(traffic[1].2 < traffic[0].2);
            } else {
                assert_eq!((traffic[1].0, traffic[1].1), (8, 32));
                assert!(traffic[1].2 > traffic[0].2);
            }
        }
        handle.shutdown().await;
        task.abort();
    }

    #[tokio::test]
    async fn decision_wide_vote_gaps_reuse_and_abstention() {
        let tmp = TempDir::new().unwrap();
        let (handle, log, task) = fixture(&tmp).await;
        let addr = handle.local_addr;
        let mut headers = AUTH.to_vec();
        headers.push(("X-Agd-Concepts", "preview"));
        headers.push(("X-Agd-Concept-Batch", "1"));
        let gap = chat_request(&format!(
            "Are at least 8 of these tickets urgent?{}{}",
            "\n- requested".repeat(8),
            "\n- a\n- b\n- c\n- d\n- e\n- f\n- g"
        ));
        let p = chat_post(addr, &gap, &headers, 200).await;
        assert_eq!(p["threshold"]["weights"], json!([8, 1, 1, 1, 1, 1, 1, 1]));
        assert_eq!(p["required"].as_object().unwrap().len(), 1);
        assert_eq!(p["first_batch"], json!(["a"]));
        headers[3].1 = "only";
        let result = chat_post(addr, &gap, &headers, 200).await;
        assert_eq!(result["choices"][0]["message"]["content"], "Yes");
        headers[3].1 = "preview";
        let settled = chat_post(addr, &tickets(32, Some(31)), &headers, 200).await;
        assert_eq!(settled["goals"]["answer"]["grounds"], json!([["z6"]]));
        assert_eq!(settled["required"], json!({}));
        let unresolved = chat_request(
            "Are at least 3 of these tickets urgent?\n- irrelevant\n- unknown\n- unknown\n- uncertain\n- uncertain",
        );
        let p = chat_post(addr, &unresolved, &headers, 200).await;
        assert_eq!(p["first_batch"], json!(["b"]));
        headers[3].1 = "only";
        let result = chat_post(addr, &unresolved, &headers, 200).await;
        assert_eq!(result["choices"][0]["message"]["content"], "Unknown");
        assert_eq!(result["usage"]["total_tokens"], 92);
        assert_eq!(log.lock().unwrap().len(), 3);
        assert!(
            log.lock()
                .unwrap()
                .iter()
                .all(|body| !std::str::from_utf8(body).unwrap().contains("irrelevant"))
        );
        handle.shutdown().await;
        task.abort();
    }

    #[tokio::test]
    async fn decision_second_round_respects_remaining_rate_capacity() {
        let tmp = TempDir::new().unwrap();
        let (handle, log, task) = fixture(&tmp).await;
        let limiter = &handle.state.rate_limiter;
        for _ in 1..limiter.config().default_rpm {
            limiter
                .check_and_record_request("tenant-a", 1, now_unix_secs())
                .unwrap();
        }
        let headers = [
            AUTH[0],
            ("X-Agd-Concepts", "only"),
            ("X-Agd-Concept-Batch", "1"),
        ];
        chat_post(handle.local_addr, &tickets(8, None), &headers, 429).await;
        assert_eq!(log.lock().unwrap().len(), 1);
        assert_eq!(
            handle.state.zdr_meter.summarize("tenant-a").prompt_tokens,
            42
        );
        handle.shutdown().await;
        task.abort();
    }

    #[tokio::test]
    async fn decision_batch_failure_never_commits_a_prefix() {
        let tmp = TempDir::new().unwrap();
        let (handle, log, task) = fixture(&tmp).await;
        let addr = handle.local_addr;
        let run = [
            AUTH[0],
            AUTH[1],
            AUTH[2],
            ("X-Agd-Concepts", "only"),
            ("X-Agd-Concept-Batch", "1"),
        ];
        let preview = [AUTH[0], AUTH[1], AUTH[2], ("X-Agd-Concepts", "preview")];
        let mut capped = run.to_vec();
        capped.push(("X-Agd-Max-Usd", "0.000000001"));
        chat_post(addr, &tickets(8, Some(7)), &capped, 402).await;
        assert_eq!(log.lock().unwrap().len(), 1);
        assert_eq!(
            chat_post(addr, &tickets(8, None), &preview, 200).await["reused"],
            json!([])
        );
        for (text, code) in [("malformed", 502), ("unknown", 200)] {
            let prompt = chat_request(&format!(
                "Are any of these tickets urgent?\n- ordinary\n- {text}"
            ));
            chat_post(addr, &prompt, &run, code).await;
            assert_eq!(
                chat_post(addr, &prompt, &preview, 200).await["reused"],
                json!([])
            );
        }
        assert_eq!(log.lock().unwrap().len(), 5);
        assert_eq!(
            handle.state.zdr_meter.summarize("tenant-a").prompt_tokens,
            5 * 42
        );
        handle.shutdown().await;
        task.abort();
    }

    fn queue_question(quantifier: &str, text: &[&str]) -> Value {
        chat_request(&format!(
            "Are {quantifier} of these tickets urgent?\n- {}",
            text.join("\n- ")
        ))
    }

    fn training_question() -> Value {
        queue_question(
            "any",
            &[
                "Queue Amber 1",
                "Queue Blue 2",
                "Queue Amber 3",
                "Queue Blue 4",
                "Queue Blue 5",
                "Queue Amber 6",
                "Queue Blue 7",
                "Queue Amber 8",
            ],
        )
    }

    #[tokio::test]
    async fn decision_learned_order_changes_only_the_plan() {
        let tmp = TempDir::new().unwrap();
        let (handle, log, task) = fixture(&tmp).await;
        let addr = handle.local_addr;
        let order = ("X-Agd-Concept-Order", "learned");
        let run = [AUTH[0], AUTH[1], AUTH[2], ("X-Agd-Concepts", "only"), order];
        let mut preview = run.to_vec();
        preview[3].1 = "preview";
        preview.push(("X-Agd-Concept-Batch", "1"));
        let fresh = queue_question("any", &["Queue Blue 10", "Queue Amber 11", "Queue Blue 12"]);
        let cold = chat_post(addr, &fresh, &preview, 200).await;
        assert_eq!(cold["first_batch"], json!(["a"]));
        chat_post(addr, &fresh, &[AUTH[0], order], 400).await;
        chat_post(addr, &fresh, &[AUTH[0], run[3], order], 400).await;
        chat_post(
            addr,
            &fresh,
            &[
                AUTH[0],
                AUTH[1],
                AUTH[2],
                run[3],
                ("X-Agd-Concept-Order", "bad"),
            ],
            400,
        )
        .await;
        // A partly answered request cannot train, even on the valid entries.
        let partial = queue_question(
            "any",
            &[
                "Queue Amber 21",
                "Queue Amber 22",
                "Queue Blue 23",
                "Queue Blue 24",
                "unknown",
            ],
        );
        chat_post(addr, &partial, &run, 200).await;
        assert_eq!(chat_post(addr, &fresh, &preview, 200).await, cold);
        // A preview never trains, and regular session caching does not opt in.
        chat_post(addr, &training_question(), &preview, 200).await;
        chat_post(
            addr,
            &queue_question(
                "any",
                &[
                    "Queue Amber 51",
                    "Queue Amber 52",
                    "Queue Blue 53",
                    "Queue Blue 54",
                ],
            ),
            &run[..4],
            200,
        )
        .await;
        assert_eq!(chat_post(addr, &fresh, &preview, 200).await, cold);
        chat_post(addr, &training_question(), &run, 200).await;
        let learned = chat_post(addr, &fresh, &preview, 200).await;
        assert_eq!(learned["first_batch"], json!(["b"]));
        assert_eq!(learned["reordered"], true);
        for field in [
            "required",
            "evidence",
            "reused",
            "goals",
            "positions",
            "expression",
            "threshold",
        ] {
            assert_eq!(learned[field], cold[field], "{field}");
        }
        let all = queue_question(
            "all",
            &["Queue Amber 30", "Queue Blue 31", "Queue Amber 32"],
        );
        assert_eq!(
            chat_post(addr, &all, &preview, 200).await["first_batch"],
            json!(["b"])
        );
        let equal = queue_question(
            "at least 2",
            &["Queue Blue 34", "Queue Amber 35", "Queue Blue 36"],
        );
        assert_eq!(
            chat_post(addr, &equal, &preview, 200).await["first_batch"],
            json!(["a"])
        );
        let heavy = queue_question("any", &["Queue Amber 35", "Queue Blue 34", "Queue Blue 34"]);
        assert_eq!(
            chat_post(addr, &heavy, &preview, 200).await["first_batch"],
            json!(["b"])
        );
        let other =
            chat_request("Are any of these tickets resolved?\n- Queue Blue 10\n- Queue Amber 11");
        assert_eq!(
            chat_post(addr, &other, &preview, 200).await["reordered"],
            false
        );
        for (i, key) in [(0, "key-b"), (2, "another-client-key-123")] {
            let mut headers = preview.clone();
            headers[i].1 = key;
            assert_eq!(chat_post(addr, &fresh, &headers, 200).await, cold);
        }
        assert_eq!(log.lock().unwrap().len(), 3);
        let mut once = run.to_vec();
        once.push(("X-Agd-Concept-Batch", "1"));
        let reply = chat_post(addr, &fresh, &once, 200).await;
        assert_eq!(reply["choices"][0]["message"]["content"], "Yes");
        assert_eq!(log.lock().unwrap().len(), 4);
        let settled = chat_post(addr, &fresh, &preview, 200).await;
        assert_eq!(settled["evidence"], json!({"b":true}));
        assert_eq!(settled["goals"]["answer"]["grounds"], json!([["b"]]));
        handle.state.decisions.purge_tenant("tenant-a");
        assert_eq!(chat_post(addr, &fresh, &preview, 200).await, cold);
        handle.shutdown().await;
        task.abort();
    }

    #[tokio::test]
    async fn decision_full_history_keeps_hits_until_a_successful_write() {
        let tmp = TempDir::new().unwrap();
        let (handle, log, task) = fixture(&tmp).await;
        let addr = handle.local_addr;
        let run = [AUTH[0], AUTH[1], AUTH[2], ("X-Agd-Concepts", "only")];
        let preview = [AUTH[0], AUTH[1], AUTH[2], ("X-Agd-Concepts", "preview")];
        let rows: Vec<_> = (1..=256).map(|id| format!("Queue Blue {id}")).collect();
        let texts: Vec<_> = rows.iter().map(String::as_str).collect();
        for chunk in texts.chunks(32) {
            let reply = chat_post(addr, &queue_question("any", chunk), &run, 200).await;
            assert_eq!(reply["choices"][0]["message"]["content"], "No");
        }
        assert_eq!(std::mem::take(&mut *log.lock().unwrap()).len(), 8);
        let first = queue_question("any", &texts[..32]);
        let p = chat_post(addr, &first, &preview, 200).await;
        assert_eq!(p["reused"].as_array().unwrap().len(), 32);
        assert_eq!(p["first_batch"], json!([]));
        chat_post(addr, &first, &run, 200).await;
        assert!(log.lock().unwrap().is_empty());

        for (text, status) in [("wrong model", 502), ("unknown", 200)] {
            chat_post(addr, &queue_question("any", &[text]), &run, status).await;
            chat_post(addr, &first, &run, 200).await;
            assert_eq!(std::mem::take(&mut *log.lock().unwrap()).len(), 1);
        }

        // Protect the oldest 31 observations during rotation. The sole
        // new record is sent once. A replay uses all 32 locally.
        let mut edited = texts[..31].to_vec();
        edited.push("Queue Blue 257");
        let revised = queue_question("any", &edited);
        for _ in 0..2 {
            let reply = chat_post(addr, &revised, &run, 200).await;
            assert_eq!(reply["choices"][0]["message"]["content"], "No");
        }
        let sent = std::mem::take(&mut *log.lock().unwrap());
        assert_eq!(sent.len(), 1);
        let payload: Value = serde_json::from_slice(&sent[0]).unwrap();
        let pairs: Value =
            serde_json::from_str(payload["messages"][1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(pairs, json!([["Is this ticket urgent?", "Queue Blue 257"]]));
        let mut hits = 0;
        for chunk in texts.chunks(32) {
            let p = chat_post(addr, &queue_question("any", chunk), &preview, 200).await;
            hits += p["reused"].as_array().unwrap().len();
        }
        assert_eq!(hits, 224);
        assert!(log.lock().unwrap().is_empty());
        handle.shutdown().await;
        task.abort();
    }

    #[tokio::test]
    async fn decision_adaptive_prices_votes_and_checks_real_replies() {
        let tmp = TempDir::new().unwrap();
        let (handle, log, task) = fixture(&tmp).await;
        let addr = handle.local_addr;
        let mut run = AUTH.to_vec();
        run.push(("X-Agd-Concepts", "only"));
        run.push(("X-Agd-Concept-Batch", "adaptive"));
        chat_post(addr, &training_question(), &run, 400).await;
        run.push(("X-Agd-Concept-Order", "learned"));
        let mut preview = run.clone();
        preview[3].1 = "preview";
        let cold = chat_post(addr, &training_question(), &preview, 200).await;
        assert_eq!(cold["first_batch"].as_array().unwrap().len(), 8);
        assert!(log.lock().unwrap().is_empty());
        chat_post(addr, &training_question(), &run, 200).await;
        assert_eq!(std::mem::take(&mut *log.lock().unwrap()).len(), 1);

        // A single, twice-weighted row costs more after JSON escaping
        // than two short ones. No forecast appears among the evidence.
        let costly = format!("Queue Amber {} 9", "\"".repeat(40));
        let body = queue_question(
            "at least 2",
            &[
                &costly,
                &costly,
                "Queue Amber 10",
                "Queue Amber 11",
                "Queue Blue 12",
            ],
        );
        let p = chat_post(addr, &body, &preview, 200).await;
        assert_eq!(p["first_batch"], json!(["b", "c"]));
        assert_eq!(p["adaptive"]["candidate"], p["first_batch"]);
        assert_eq!(p["adaptive"]["recent_trials"], 0);
        assert_eq!(p["evidence"], json!({}));
        assert!(p["goals"]["answer"].is_null());
        let reply = chat_post(addr, &body, &run, 200).await;
        assert_eq!(reply["choices"][0]["message"]["content"], "Yes");
        let sent = std::mem::take(&mut *log.lock().unwrap());
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0].len(),
            p["adaptive"]["candidate_bytes"].as_u64().unwrap() as usize
        );
        let payload: Value = serde_json::from_slice(&sent[0]).unwrap();
        let pairs: Vec<[String; 2]> =
            serde_json::from_str(payload["messages"][1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(
            pairs.iter().map(|p| p[1].as_str()).collect::<Vec<_>>(),
            ["Queue Amber 10", "Queue Amber 11"]
        );
        let cached = chat_post(addr, &body, &preview, 200).await;
        assert_eq!(cached["reused"], json!(["b", "c"]));
        assert_eq!(cached["first_batch"], json!([]));

        // A reversed label followed by an invalid or abstaining fallback
        // cannot commit the opening. The caller sees the failure or Unknown.
        for (text, status) in [("wrong model", 502), ("unknown", 200)] {
            let body = queue_question("any", &[text, "Queue Amber 1000"]);
            let p = chat_post(addr, &body, &preview, 200).await;
            assert_eq!(p["first_batch"], json!(["b"]));
            assert_eq!(p["adaptive"]["recent_trials"], 0);
            let reply = chat_post(addr, &body, &run, status).await;
            if status == 200 {
                assert_eq!(reply["choices"][0]["message"]["content"], "Unknown");
            }
            assert_eq!(std::mem::take(&mut *log.lock().unwrap()).len(), 2);
            assert_eq!(chat_post(addr, &body, &preview, 200).await, p);
        }
        handle.shutdown().await;
        task.abort();
    }

    #[tokio::test]
    async fn decision_adaptive_replays_skipped_openings_after_one_sided_misses() {
        let mut totals = Vec::new();
        // All arms pay for training. Amber then fails eight times without
        // any positive examples that could trigger the reversal detector.
        // Subsequent fresh records restore the original signal.
        for strategy in ["1", "32", "adaptive"] {
            let tmp = TempDir::new().unwrap();
            let (handle, log, task) = fixture(&tmp).await;
            let addr = handle.local_addr;
            let mut run = vec![
                AUTH[0],
                AUTH[1],
                AUTH[2],
                ("X-Agd-Concepts", "only"),
                ("X-Agd-Concept-Order", "learned"),
            ];
            chat_post(addr, &training_question(), &run, 200).await;
            let warm = std::mem::take(&mut *log.lock().unwrap());
            assert_eq!(warm.len(), 1);
            let (mut calls, mut bytes) = (1, warm[0].len());
            run.push(("X-Agd-Concept-Batch", strategy));
            let mut preview = run.clone();
            preview[3].1 = "preview";
            for step in 0..32usize {
                let hit = step >= 8;
                let amber = format!("Queue Amber {}", if hit { 200 + step } else { 1000 + step });
                let blue = format!("Queue Blue {} {}", r#"λ\""#, 300 + step);
                let body = queue_question("any", &[&blue, &amber]);
                let p = chat_post(addr, &body, &preview, 200).await;
                assert!(log.lock().unwrap().is_empty());
                let answer = chat_post(addr, &body, &run, 200).await;
                assert_eq!(
                    answer["choices"][0]["message"]["content"],
                    if hit { "Yes" } else { "No" }
                );
                let sent = std::mem::take(&mut *log.lock().unwrap());
                let size = sent.iter().map(Vec::len).sum::<usize>();
                calls += sent.len();
                bytes += size;
                if strategy == "adaptive" {
                    let advice = &p["adaptive"];
                    assert_eq!(advice["candidate"], json!(["b"]));
                    assert_eq!(advice["recent_trials"], step.min(8));
                    assert_eq!(advice["recent_settled"], step.saturating_sub(8).min(8));
                    let split = advice["split"].as_bool().unwrap();
                    if step == 0 || step >= 16 {
                        assert!(split);
                    } else if step <= 8 {
                        assert!(!split);
                    }
                    let expected = if split {
                        assert_eq!(p["first_batch"], json!(["b"]));
                        assert_eq!(p["reordered"], true);
                        assert_eq!(sent[0].len(), advice["candidate_bytes"]);
                        if hit {
                            "candidate_bytes"
                        } else {
                            "max_split_bytes"
                        }
                    } else {
                        assert_eq!(p["first_batch"], json!(["a", "b"]));
                        assert_eq!(p["reordered"], false);
                        "one_batch_bytes"
                    };
                    assert_eq!(advice[expected], size);
                }
            }
            eprintln!("one-sided {strategy}: {calls} calls, {bytes} bytes");
            totals.push((calls, bytes));
            handle.shutdown().await;
            task.abort();
        }
        assert_eq!(totals[0].0, 41);
        assert_eq!(totals[1].0, 33);
        assert_eq!(totals[2].0, 34);
        assert!(totals[2].1 < totals[0].1 && totals[2].1 < totals[1].1);
    }

    #[tokio::test]
    async fn decision_learned_order_replay_and_reversal() {
        let tmp = TempDir::new().unwrap();
        let (handle, log, task) = fixture(&tmp).await;
        let addr = handle.local_addr;
        let mut traces = Vec::new();
        // All arms pay for the same unbatched opening. Every later ID is
        // new. Alternate any/all, rotating the decisive row through all slots.
        let strategies = ["stable", "learned", "one batch", "adaptive"];
        for strategy in strategies {
            let mut headers = AUTH.to_vec();
            headers.push(("X-Agd-Concepts", "only"));
            if strategy != "stable" {
                headers[0].1 = "key-b";
            }
            if strategy == "adaptive" {
                headers[2].1 = "adaptive-batch-session";
                headers.push(("X-Agd-Concept-Order", "learned"));
                headers.push(("X-Agd-Concept-Batch", "adaptive"));
            } else if strategy == "learned" {
                headers.push(("X-Agd-Concept-Order", "learned"));
            } else if strategy == "one batch" {
                headers[2].1 = "one-batch-control-session";
            }
            chat_post(addr, &training_question(), &headers, 200).await;
            let warm = std::mem::take(&mut *log.lock().unwrap());
            assert_eq!(warm.len(), 1);
            if matches!(strategy, "stable" | "learned") {
                headers.push(("X-Agd-Concept-Batch", "1"));
            }
            let mut trace = vec![(warm.len(), warm[0].len())];
            for (base, steps) in [(100, 16), (1000, 8)] {
                for step in 0..steps {
                    let any = step % 2 == 0;
                    let hit = if base == 100 { step / 2 } else { step };
                    let rows: Vec<_> = (0..8)
                        .map(|pos| {
                            let positive = (pos == hit) == any;
                            let label = if positive ^ (base >= 1000) {
                                "Amber"
                            } else {
                                "Blue"
                            };
                            format!("Queue {label} {}", base + step * 8 + pos)
                        })
                        .collect();
                    let body = queue_question(
                        if any { "any" } else { "all" },
                        &rows.iter().map(String::as_str).collect::<Vec<_>>(),
                    );
                    let reply = chat_post(addr, &body, &headers, 200).await;
                    assert_eq!(
                        reply["choices"][0]["message"]["content"],
                        if any { "Yes" } else { "No" }
                    );
                    let sent = std::mem::take(&mut *log.lock().unwrap());
                    assert!(!sent.is_empty(), "a forecast cannot settle a new row");
                    assert_eq!(reply["usage"]["prompt_tokens"], 42 * sent.len());
                    trace.push((sent.len(), sent.iter().map(Vec::len).sum()));
                }
            }
            traces.push(trace);
        }
        let sum =
            |rows: &[(usize, usize)]| rows.iter().fold((0, 0), |(a, b), (n, m)| (a + n, b + m));
        for (label, trace) in strategies.iter().zip(&traces) {
            eprintln!(
                "{label} (calls, bytes) opening {:?}, fresh {:?}, reversal {:?}, first reversal {:?}, total {:?}",
                trace[0],
                sum(&trace[1..17]),
                sum(&trace[17..]),
                trace[17],
                sum(trace)
            );
        }
        assert_eq!(traces[0][0], traces[1][0]);
        assert_eq!(traces[0][0], traces[2][0]);
        assert_eq!(sum(&traces[2]).0, 25);
        assert_eq!(sum(&traces[0][1..17]).0, 72);
        assert_eq!(sum(&traces[1][1..17]).0, 16);
        assert_eq!((traces[0][17].0, traces[1][17].0), (1, 8));
        assert_eq!(traces[1][18].0, 2, "discard the contradicted prior");
        assert_eq!(traces[1].last().unwrap().0, 1, "learn the reversed pattern");
        assert_eq!(traces[3][..17], traces[1][..17]);
        assert_eq!(traces[3][17].0, 2);
        assert!(traces[3].iter().all(|&(calls, _)| calls <= 2));
        assert!(sum(&traces[3]).0 < sum(&traces[1]).0);
        assert!(sum(&traces[3]).1 < sum(&traces[1]).1);
        handle.shutdown().await;
        task.abort();
    }
}
