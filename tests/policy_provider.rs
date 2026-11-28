use ascout::control_plane::policy::{Decision, ModelProviderProcess, PolicyEngine};
use serde_json::json;
use std::{
    path::Path,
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
    let engine = PolicyEngine::new(
        Path::new("/usr/bin/python3").into(),
        Duration::from_secs(1),
    )
    .unwrap();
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
    for _ in 0..2 {
        assert_eq!(
            engine
                .evaluate_with_provider(&policy, Decision::Effect, Some("model_explore"), &data, &models, 1, &provider)
                .unwrap(),
            json!({"mode":"allow"})
        );
    }
    assert!(engine.evaluate(&policy, Decision::Effect, Some("model_explore"), &data).is_err());
    assert!(
        engine
            .evaluate_with_provider(&policy, Decision::Effect, Some("model_explore"), &data, &models, 0, &provider)
            .is_err()
    );
    assert!(
        engine
            .evaluate_with_capabilities(
                &policy,
                Decision::Effect,
                Some("model_explore"),
                &data,
                &models,
                1,
                &mut |_, _| Ok(json!({"text":"invalid"}))
            )
            .is_err()
    );
    let blocked = ModelProviderProcess {
        executable: "/usr/bin/python3".into(),
        arguments: vec!["-c".into(), "import time;time.sleep(60)".into()],
        environment: Default::default(),
    };
    let cancelled = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            cancelled.store(true, Ordering::Release);
        });
        let error = engine
            .evaluate_with_provider_cancellable(
                &policy,
                Decision::Effect,
                Some("model_explore"),
                &data,
                &models,
                1,
                &blocked,
                &cancelled,
                None,
            )
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
    });
    assert_eq!(
        engine
            .evaluate_with_provider(&policy, Decision::Effect, Some("model_explore"), &data, &models, 1, &blocked)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::TimedOut
    );
    assert_eq!(
        engine
            .evaluate_with_provider(&policy, Decision::Effect, Some("model_explore"), &data, &models, 1, &provider)
            .unwrap(),
        json!({"mode":"allow"})
    );

    let unavailable = ModelProviderProcess {
        executable: "/usr/bin/false".into(),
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
    let result = engine.evaluate_with_provider_cancellable(
        &policy, Decision::Predict, Some("model_explore"), &predict, &["deepseek/deepseek-flash".into()], 1,
        &unavailable, &AtomicBool::new(false), Some(Duration::from_secs(10)),
    ).unwrap();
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
            engine.evaluate_with_capabilities(
                policy,
                Decision::Predict,
                Some("model_explore"),
                &predict,
                &["fake/small".into()],
                1,
                &mut |_, _| {
                    started.send(()).unwrap();
                    blocked.recv_timeout(Duration::from_secs(3)).unwrap();
                    Ok(json!({}))
                },
            )
        });
        waiting.recv_timeout(Duration::from_secs(3)).unwrap();
        let start = Instant::now();
        assert_eq!(
            engine
                .evaluate(policy, Decision::Match, Some("model_explore"), &match_data)
                .unwrap()["verdict"],
            "incompatible"
        );
        assert_eq!(
            engine
                .evaluate(policy, Decision::Dispose, Some("model_explore"), &dispose)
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
