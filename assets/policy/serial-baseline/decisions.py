"""Keep all operations on the authority branch for serial measurements."""


def launch(data, *, policy_config, capabilities):
    return False


def predict(data, *, policy_config, capabilities):
    return {'abstain': True, 'reason': 'serial_baseline'}


def extent(data, *, policy_config, capabilities):
    return 'stop'


def effect(data, *, policy_config, capabilities):
    return {'mode': 'allow'}


def rebalance(data, *, policy_config, capabilities):
    return []


def match_proposal(data, *, policy_config, capabilities):
    return {'verdict': 'indeterminate'}


def dispose(data, *, policy_config, capabilities):
    return {'actions': []}
