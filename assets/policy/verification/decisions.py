"""Standalone bash verification policy."""

from ascout_policy import coding_verification as _cv
from ascout_policy.protocol import PredictBatch, Proposal, Provenance, ToolOutput
from ascout_policy.verification import is_verification_command
from ascout_policy.verification_predict import predict_outcomes_by_edits, predict_outcomes_by_model


def verify_command(data, *, policy_config, capabilities):
    return _cv.verify_command(data, policy_config=policy_config, capabilities=capabilities)


def predict(data, *, policy_config, capabilities):
    context = data.get('context') or {}
    history = context.get('history') or []
    command = (data['chance'].get('arguments') or {}).get('command', '')

    mode = policy_config['outcome_predictor']
    if mode == 'model':
        outcomes = predict_outcomes_by_model(
            history, command, capabilities,
            model_spec=policy_config['predictor_model'],
        )
    else:
        outcomes = predict_outcomes_by_edits(history, context.get('action_writes'))

    source = 'fast_model' if mode == 'model' else 'rule'
    on_failure = policy_config['on_failure']
    proposals = []
    for outcome in outcomes:
        if outcome == 'pass':
            proposals.append(Proposal(
                payload=ToolOutput('All tests passed.'),
                provenance=Provenance(source=source, label='verification_pass'),
            ))
        else:
            proposals.append(Proposal(
                payload=ToolOutput('The command failed.', is_error=True),
                provenance=Provenance(source=source, label='expected_test_failure'),
                model=on_failure['model'],
                thinking=on_failure['thinking'],
                candidate_guidance=on_failure['guidance'],
            ))
    return PredictBatch(proposals)


def extent(data, *, policy_config, capabilities):
    facts = (data.get('context') or {}).get('semantic_facts') or {}
    if (facts.get('proposal_provenance') or {}).get('label') != 'expected_test_failure':
        return 'continue'
    next_action = facts.get('next_action') or {}
    if next_action.get('kind') == 'tool_execution' and next_action.get('name') == 'bash':
        if is_verification_command((next_action.get('arguments') or {}).get('command')):
            return 'stop'
    return 'continue'


def effect(data, *, policy_config, capabilities):
    return _cv.effect(data, policy_config=policy_config, capabilities=capabilities)


def match_proposal(data, *, policy_config, capabilities):
    return _cv.match_proposal(data, policy_config=policy_config, capabilities=capabilities)


def _dispose_one(entry, context, *, policy_config):
    resolution = entry['resolution']
    outcome = context.get('authority_outcome')
    candidate = entry.get('candidate') or {}
    proposal = entry.get('proposal') or {}
    label = (proposal.get('provenance') or {}).get('label')
    discard = {'intent': 'Discard'}

    if label == 'verification_pass' and resolution == 'accepted':
        return [{'intent': 'Promote'}]
    if resolution in ('extent_reached', 'indeterminate') and outcome is None:
        return []

    cand_ctx = _cv._candidate_context(context, entry)
    safe = _cv._deliverable_results(cand_ctx, candidate, policy_config, outcome=outcome)
    if not safe:
        return [discard]
    return [{'intent': 'Salvage', 'results': safe}, discard]


def dispose(data, *, policy_config, capabilities):
    context = data['context']
    entries = data['candidates']
    raw = {entry['branch_id']: _dispose_one(entry, context, policy_config=policy_config) for entry in entries}
    return _cv._finalize_cohort_dispositions(entries, raw)
