"""Keep all operations on the authority branch for serial measurements."""

import ascout_policy as ap


def predict() -> ap.Abstain:
    return ap.Abstain(reason='serial_baseline')


def match_proposal() -> ap.Match:
    return ap.Match.incompatible()


def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    return ap.Dispose({
        cand.branch_id: ap.Discard() if cand.is_finished else ap.Wait()
        for cand in candidates
    })
