use ascout::control_plane::policy::{Decision, ModelCapability, PolicyEngine};
use serde_json::json;
use std::time::Duration;

#[test]
fn compiled_policy_fake_provider_schema_and_revocation() {
    let directory = tempfile::tempdir().unwrap();
    let yaml = include_str!("../assets/policy/coding/policy.yaml")
        .replacen("  - name: model_explore\n", "  - name: model_explore\n    effect: provider_test_effect\n", 1)
        .replacen("    predict:\n      history:", "    predict:\n      function: predict_from_history\n      history:", 1);
    std::fs::write(directory.path().join("policy.yaml"), yaml).unwrap();
    let source = concat!(
        include_str!("../assets/policy/coding/decisions.py"),
        r#"

def provider_test_effect(capabilities: ap.Capabilities | None) -> ap.Effect:
    reply = capabilities.model_complete({"provider": "fake", "model": "small", "prompt": "allow", "max_tokens": 4})
    return ap.Effect(mode=ap.EffectMode(reply["text"]))
"#,
    );
    std::fs::write(directory.path().join("decisions.py"), source).unwrap();
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|directory| directory.join("python3"))
        .find(|path| path.is_file())
        .expect("python3 on PATH");
    let engine = PolicyEngine::new(
        std::path::absolute(&python).unwrap(),
        Duration::from_secs(1),
    ).unwrap();
    let policy = engine
        .compile(&directory.path().join("policy.yaml"))
        .unwrap();
    let data = json!({"effect":{},"context":{}});
    let models = vec!["fake/small".into()];
    let evaluate_with_provider = |requests| {
        engine.evaluate(&policy, Decision::Effect, Some("model_explore"), &data, Some(ModelCapability {
            models: &models, requests, cancelled: None, timeout: None,
            complete: &mut |request, _| Ok(json!({"text": request["prompt"]})),
        }))
    };
    for _ in 0..2 {
        assert_eq!(evaluate_with_provider(1).unwrap(), json!({"mode":"allow"}));
    }
    assert!(engine.evaluate(&policy, Decision::Effect, Some("model_explore"), &data, None).is_err());
    assert!(evaluate_with_provider(0).is_err());
    assert!(
        engine
            .evaluate(&policy, Decision::Effect, Some("model_explore"), &data, Some(ModelCapability {
                models: &models,
                requests: 1,
                complete: &mut |_, _| Ok(json!({"text":"invalid"})),
                cancelled: None,
                timeout: None,
            }))
            .is_err()
    );
    let predict = json!({
        "chance": {"kind":"model_inference"}, "assumption_set": [],
        "context": {
            "history": [
                {"tool_name":"bash", "arguments":{"command":"pytest tests"},
                    "status":"succeeded", "content":"1 passed", "timestamp_ms":1},
                {"tool_name":"edit", "arguments":{"path":"src.py"}, "status":"succeeded", "timestamp_ms":2}
            ]
        }
    });
    let result = engine.evaluate(&policy, Decision::Predict, Some("model_explore"), &predict, Some(ModelCapability {
        models: &["deepseek/deepseek-flash".into()], requests: 1,
        complete: &mut |_, _| Ok(json!({"text": null})),
        cancelled: None, timeout: Some(Duration::from_secs(10)),
    })).unwrap();
    assert_eq!(result["proposals"][0]["payload"]["tool_calls"][0]["arguments"]["command"], "pytest tests");
    assert_eq!(result["proposals"][0]["provenance"]["label"], "active_post_edit_test");
}


#[test]
fn match_and_dispose_run_while_predict_waits_for_model() {
    use std::{sync::mpsc, time::Instant};

    let directory = tempfile::tempdir().unwrap();
    let yaml = include_str!("../assets/policy/coding/policy.yaml").replacen(
        "    predict:\n      history: {mode: transcript_tail, max_entries: 30}",
        "    predict:\n      function: blocked_predict",
        1,
    );
    std::fs::write(directory.path().join("policy.yaml"), yaml).unwrap();
    std::fs::write(directory.path().join("decisions.py"), concat!(
        include_str!("../assets/policy/coding/decisions.py"),
        r#"

def blocked_predict(capabilities: ap.Capabilities | None) -> ap.Abstain:
    capabilities.model_complete({"provider": "fake", "model": "small", "prompt": "wait", "max_tokens": 4})
    return ap.Abstain()
"#,
    )).unwrap();
    let engine = PolicyEngine::default();
    let policy = engine
        .compile(&directory.path().join("policy.yaml"))
        .unwrap();
    let predict = json!({"chance": {}, "assumption_set": [], "context": {}});
    let match_data = json!({
        "proposal": {},
        "evidence": {},
        "context": {
            "operation_id": "op",
            "authority": {},
            "candidate": {"speculation_kind": "model_inference"},
            "authority_outcome": {},
            "authority_observations": [],
            "history": [],
            "action_freshness": {},
            "policy_state": {},
            "candidate_results": [],
            "workspace": "/tmp",
        },
    });
    let dispose = json!({
        "parent_branch_id": "authority",
        "candidates": [{
            "branch_id": "b1",
            "chance_id": "c1",
            "operation_id": "op",
            "match": {"verdict": "compatible"},
            "is_finished": false,
            "yielded": false,
            "candidate": {"full_acceptance_eligible": true},
            "proposal": {},
            "candidate_results": [],
            "usage": {},
        }],
        "context": {
            "authority_outcome": {},
            "workspace": "/tmp",
            "policy_state": {},
        },
    });
    std::thread::scope(|scope| {
        let (started, waiting) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (engine, policy) = (&engine, &policy);
        let prediction = scope.spawn(move || {
            engine.evaluate(policy, Decision::Predict, Some("model_explore"), &predict, Some(ModelCapability {
                models: &["fake/small".into()], requests: 1, cancelled: None, timeout: None,
                complete: &mut |_, _| {
                    started.send(()).unwrap();
                    blocked.recv_timeout(Duration::from_secs(3)).unwrap();
                    Ok(json!({}))
                },
            }))
        });
        waiting.recv_timeout(Duration::from_secs(3)).unwrap();
        let start = Instant::now();
        assert_eq!(
            engine
                .evaluate(policy, Decision::Match, Some("model_explore"), &match_data, None)
                .unwrap()["verdict"],
            "incompatible"
        );
        assert_eq!(
            engine
                .evaluate(policy, Decision::Dispose, Some("model_explore"), &dispose, None)
                .unwrap()["b1"],
            json!({"intent": "Promote"})
        );
        assert!(
            start.elapsed() < Duration::from_millis(1500),
            "match and dispose took {:?}",
            start.elapsed()
        );
        release.send(()).unwrap();
        assert_eq!(
            prediction.join().unwrap().unwrap(),
            json!({"abstain": true})
        );
    });
}
