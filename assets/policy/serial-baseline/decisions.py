"""Keep all operations on the authority branch for serial measurements."""


def predict(data, *, policy_config, capabilities):
    return {'abstain': True, 'reason': 'serial_baseline'}


def match_proposal(data, *, policy_config, capabilities):
    return {'verdict': 'indeterminate'}


def dispose(data, *, policy_config, capabilities):
    return {'dispositions': {entry['branch_id']: {'actions': []} for entry in data['candidates']}}
