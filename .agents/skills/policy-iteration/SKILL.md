---
name: policy-iteration
description: Design or revise an AScout policy from a paper, a new idea, or recorded runs.
---

Start by identifying what the strategy assumes and what the controller must still enforce. For a paper, map each relevant claim to a decision and an observable fact. For a new strategy, start with a useful positive example and a counterexample. For recorded runs, calibrate first and diagnose only what the evidence can reproduce.

1. **Explore.** Use an isolated trial branch and diagnostic examples. Temporary patches are fine to locate the cause; keep the holdout separate and do not use it for tuning.
2. **Consolidate and verify.** Remove trial patches and one-off conditions; express the result in the general flow under `AGENTS.md`. Run `ascout policy calibrate`, `ascout policy compare --holdout --decision all`, and `ascout policy check`. For replay acceptance, run `node tools/replay/compare.ts SOURCE_RUN REPLAY_RUN REPLAY_REPORT` with the chosen report path. Review aggregate changes before proposing adoption.

Default to zero real model calls; get separate user approval before any real call. This skill guides work, not approval. Record stable strategy assumptions and compromises in `assets/policy/<name>/README.md`, not copies of the configuration.
