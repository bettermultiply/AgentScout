"""Standalone bash verification policy."""

from ascout_policy import coding_verification as _cv
from ascout_policy.protocol import PredictBatch, Proposal, Provenance, ToolOutput
from ascout_policy.readonly_salvage import collect_readonly_salvage
from ascout_policy.shell_split import split_pipeline_stages, top_level_statements
from ascout_policy.verification import (
    is_verification_command,
    verification_exit_code,
    verification_stage_index,
)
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


def _stage_exit_code(command, outcome):
    stmts = top_level_statements(command)
    if not stmts or len(stmts) != 1:
        return None
    stages = split_pipeline_stages(stmts[0][1])
    idx = verification_stage_index(stmts[0][1])
    if idx is None:
        return None
    if len(stages) > 1:
        details = outcome.get('details') if isinstance(outcome.get('details'), dict) else {}
        records = outcome.get('subcommands', details.get('subcommands'))
        if isinstance(records, list) and records and isinstance(records[0], dict):
            pipeline = records[0].get('pipestatus')
            if isinstance(pipeline, list) and idx < len(pipeline) and type(pipeline[idx]) is int:
                return pipeline[idx]
        return None
    return verification_exit_code(outcome)


def match(data, *, policy_config, capabilities):
    context = data.get('context') or {}
    outcome = (data.get('evidence') or {}).get('outcome', context.get('authority_outcome'))
    label = ((data.get('proposal') or {}).get('provenance') or {}).get('label')
    if not isinstance(outcome, dict):
        return {'verdict': 'incompatible'}

    command = ((context.get('authority') or {}).get('arguments') or {}).get('command')
    code = _stage_exit_code(command, outcome)
    if label == 'verification_pass' and code == 0:
        return {'verdict': 'compatible'}

    verdict = 'compatible' if label == 'expected_test_failure' and code is not None and 1 <= code < 126 else 'incompatible'
    salvageable = collect_readonly_salvage(context, context.get('candidate'), policy_config)
    if salvageable:
        return {'verdict': verdict, 'details': {'salvageable_results': salvageable}}
    return {'verdict': verdict}


def dispose(data, *, policy_config, capabilities):
    discard = {'intent': 'Discard'}
    dispositions = {}
    promoted = False
    for entry in data['candidates']:
        bid = entry['branch_id']
        label = ((entry.get('proposal') or {}).get('provenance') or {}).get('label')
        if label == 'verification_pass' and entry['resolution'] == 'accepted' and not promoted:
            promoted = True
            dispositions[bid] = {'actions': [{'intent': 'Promote'}]}
            continue
        details = (entry.get('match') or {}).get('details') or {}
        safe = details.get('salvageable_results') or []
        dispositions[bid] = {'actions': [{'intent': 'Salvage', 'results': safe}, discard] if safe else [discard]}
    return {'dispositions': dispositions}
