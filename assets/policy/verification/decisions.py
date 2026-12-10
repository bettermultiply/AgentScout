"""Standalone bash verification policy."""

from ascout_policy import coding_verification as _cv


def verify_command(data, *, policy_config, capabilities):
    return _cv.verify_command(data, policy_config=policy_config, capabilities=capabilities)


def predict(data, *, policy_config, capabilities):
    return _cv.predict(data, policy_config=policy_config, capabilities=capabilities)


def extent(data, *, policy_config, capabilities):
    return _cv.extent(data, policy_config=policy_config, capabilities=capabilities)


def effect(data, *, policy_config, capabilities):
    return _cv.effect(data, policy_config=policy_config, capabilities=capabilities)


def match_proposal(data, *, policy_config, capabilities):
    return _cv.match_proposal(data, policy_config=policy_config, capabilities=capabilities)


def dispose(data, *, policy_config, capabilities):
    return _cv.dispose(data, policy_config=policy_config, capabilities=capabilities)
