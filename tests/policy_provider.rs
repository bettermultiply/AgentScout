use ascout::control_plane::policy::{Decision, ModelCapability, ModelProviderProcess, PolicyEngine};
use serde_json::json;
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

#[test]
fn compiled_policy_fake_provider_schema_and_revocation() {
    let directory = tempfile::tempdir().unwrap();
    let yaml = include_str!("../assets/policy/coding/policy.yaml")
        .replacen("    function: effect\n", "    function: provider_test_effect\n", 1)
        .replacen("    function: predict\n", "    function: predict_from_history\n", 1);
    std::fs::write(directory.path().join("policy.yaml"), yaml).unwrap();
    let source = concat!(
        include_str!("../assets/policy/coding/decisions.py"),
        r#"

def provider_test_effect(data, *, policy_config, capabilities):
    reply = capabilities.model_complete({"provider": "fake", "model": "small", "prompt": "allow", "max_tokens": 4})
    return {"mode": reply["text"]}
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
    let data = json!({"effect_descriptor":{},"context":{}});
    let models = vec!["fake/small".into()];
    let provider = ModelProviderProcess {
        executable: "node".into(),
        arguments: vec!["tests/fixtures/policy-provider-service.mjs".into()],
        environment: Default::default(),
    };
    let evaluate_with_provider = |requests, provider: &ModelProviderProcess, cancelled| {
        engine.evaluate(&policy, Decision::Effect, Some("model_explore"), &data, Some(ModelCapability {
            models: &models, requests, cancelled, timeout: None,
            complete: &mut |request, deadline| provider.complete_cancellable(request, deadline, cancelled),
        }))
    };
    for _ in 0..2 {
        assert_eq!(
            evaluate_with_provider(1, &provider, None)
                .unwrap(),
            json!({"mode":"allow"})
        );
    }
    assert!(engine.evaluate(&policy, Decision::Effect, Some("model_explore"), &data, None).is_err());
    assert!(
        evaluate_with_provider(0, &provider, None)
            .is_err()
    );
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
    let blocked = ModelProviderProcess {
        executable: "python3".into(),
        arguments: vec!["-c".into(), "import time;time.sleep(60)".into()],
        environment: Default::default(),
    };
    let cancelled = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            cancelled.store(true, Ordering::Release);
        });
        let error = evaluate_with_provider(1, &blocked, Some(&cancelled))
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
    });
    assert_eq!(
        evaluate_with_provider(1, &blocked, None)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::TimedOut
    );
    assert_eq!(
        evaluate_with_provider(1, &provider, None)
            .unwrap(),
        json!({"mode":"allow"})
    );

    let unavailable = ModelProviderProcess {
        executable: "false".into(),
        arguments: vec![],
        environment: Default::default(),
    };
    let predict = json!({
        "chance_context": {"kind":"model_inference"}, "process_context": {},
        "capability_context": {}, "assumption_set": [],
        "history": [
            {"tool_name":"bash", "arguments":{"command":"pytest tests"},
                "status":"succeeded", "content":"1 passed", "timestamp_ms":1},
            {"tool_name":"edit", "arguments":{"path":"src.py"}, "status":"succeeded", "timestamp_ms":2}
        ]
    });
    let not_cancelled = AtomicBool::new(false);
    let result = engine.evaluate(&policy, Decision::Predict, Some("model_explore"), &predict, Some(ModelCapability {
        models: &["deepseek/deepseek-flash".into()], requests: 1,
        complete: &mut |request, deadline| unavailable.complete_cancellable(request, deadline, Some(&not_cancelled)),
        cancelled: Some(&not_cancelled), timeout: Some(Duration::from_secs(10)),
    })).unwrap();
    assert_eq!(result["proposals"][0]["payload"]["tool_calls"][0]["arguments"]["command"], "pytest tests");
    assert_eq!(result["proposals"][0]["provenance"]["label"], "active_post_edit_test");
}


#[test]
fn match_and_dispose_run_while_predict_waits_for_model() {
    use std::{sync::mpsc, time::Instant};

    let directory = tempfile::tempdir().unwrap();
    let yaml = include_str!("../assets/policy/coding/policy.yaml").replacen(
        "    function: predict\n",
        "    function: blocked_predict\n",
        1,
    );
    std::fs::write(directory.path().join("policy.yaml"), yaml).unwrap();
    std::fs::write(directory.path().join("decisions.py"), concat!(
        include_str!("../assets/policy/coding/decisions.py"),
        r#"

def blocked_predict(data, *, policy_config, capabilities):
    capabilities.model_complete({"provider": "fake", "model": "small", "prompt": "wait", "max_tokens": 4})
    return {"abstain": True}
"#,
    )).unwrap();
    let engine = PolicyEngine::default();
    let policy = engine
        .compile(&directory.path().join("policy.yaml"))
        .unwrap();
    let predict = json!({"chance_context": {}, "process_context": {}, "assumption_set": [], "capability_context": {}, "history": []});
    let match_data = json!({"proposal": {}, "evidence": {}, "outcome": {}, "match_context": {"operation_id": "op", "authority": {}, "candidate": {}}});
    let dispose = json!({"branch": {}, "resolution": "accepted", "context": {}});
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
                .unwrap()["actions"],
            json!([{"intent": "Promote"}])
        );
        assert!(
            start.elapsed() < Duration::from_millis(250),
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
