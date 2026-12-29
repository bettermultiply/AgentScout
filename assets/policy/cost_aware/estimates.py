"""Cost estimates and posterior updates shared by the policy decisions."""
import math
import time

# Deployment-local settings. Rates are USD/token, latency fallbacks are seconds.
# No real provider rate is assumed; set model and prices to enable tool_to_model.
CONFIG = {
    'alpha': 0.5, 'lambda': 1.0, 'gamma': 0.1, 'max_active': 2,
    'model': 'deepseek/deepseek-flash', 'prices': {'deepseek/deepseek-flash': {'input': 0.0000003, 'output': 0.0000012}}, 'allow_readonly_bash': True, 'input_tokens': 4000, 'output_tokens': 500,
    'read_cost': 0.00001, 'read_seconds': 0.03, 'model_seconds': 2.0, 'bootstrap_read': 'README.md',
    'min_probability_for_uncertain_cost': 0.5, 'output_cv_limit': 0.6,
    'output_min_samples': 5, 'max_speculative_usd': None,
    'allow_workspace_writes': False, 'tool_output_equivalence': 'exact',
    'dependencies': {'tool_to_model': 'conditional_output', 'model_to_tool': 'conditional_output'},
    'router_k': 3, 'rare_probability': 0.15,
    'low_bound_streak': 3, 'recheck_ms': 250, 'max_recheck_ms': 5000,
}
POSTERIOR = 'cost_aware.posterior.v1'
LIVE = 'cost_aware.trials'
WINDOW = 600


def beta_fraction(a, b, x):
    """Continued fraction for the regularized incomplete beta function."""
    tiny = 1e-300
    c, d = 1.0, 1.0 - (a + b) * x / (a + 1)
    d = 1.0 / nonzero(d, tiny)
    value = d
    for i in range(1, 1025):
        m = 2 * i
        even = i * (b - i) * x / ((a + m - 1) * (a + m))
        odd = -(a + i) * (a + b + i) * x / ((a + m) * (a + m + 1))
        for term in (even, odd):
            d = 1.0 / nonzero(1.0 + term * d, tiny)
            c = nonzero(1.0 + term / c, tiny)
            delta = d * c
            value *= delta
        if abs(delta - 1.0) < 2e-14:
            return value
    raise ArithmeticError('incomplete beta did not converge')


def nonzero(value, tiny):
    return value if abs(value) >= tiny else math.copysign(tiny, value)


def beta_quantile(q, a, b):
    if not 0 <= q <= 1 or not (a > 0 and b > 0):
        raise ValueError('invalid Beta quantile parameters')
    if q in (0, 1):
        return float(q)
    normalizer = math.lgamma(a + b) - math.lgamma(a) - math.lgamma(b)
    low, high = 0.0, 1.0
    for _ in range(80):
        x = (low + high) / 2
        if x == low or x == high:
            break
        front = math.exp(normalizer + a * math.log(x) + b * math.log1p(-x))
        if x < (a + 1) / (a + b + 2):
            cdf = front * beta_fraction(a, b, x) / a
        else:
            cdf = 1 - front * beta_fraction(b, a, 1 - x) / b
        if cdf < q:
            low = x
        else:
            high = x
    return (low + high) / 2


def read_posterior(capabilities):
    raw = capabilities.record_read(POSTERIOR, scope='all') if capabilities is not None else None
    types, tasks = {}, {}
    for entry in raw if isinstance(raw, list) else [raw]:
        if not isinstance(entry, dict):
            continue
        value = entry.get('value', entry)
        if not isinstance(value, dict):
            continue
        for kind, delta in value.get('types', {}).items():
            row = types.get(kind, {})
            types[kind] = {
                's': row.get('s', 0) + delta.get('s', 0),
                'f': row.get('f', 0) + delta.get('f', 0),
                'window': [*row.get('window', ()), *delta.get('window', ())][-WINDOW:],
                'drift_until_ms': max(row.get('drift_until_ms', 0), delta.get('drift_until_ms', 0)),
            }
        tasks.update(dict.fromkeys(value.get('tasks', ())))
    return {'types': types, 'tasks': list(tasks)}


def settings(capabilities, policy_config=None):
    # Only operational knobs can change mid-session. Classification and pricing
    # are versioned with the deployed policy.
    live = (capabilities.record_read('cost_aware.settings', scope='latest') or {}) if capabilities is not None else {}
    config = dict(CONFIG)
    config['prices'] = dict(CONFIG['prices'])
    config['prices'].update(live.get('prices', {}))
    for key in ('model', 'allow_readonly_bash', 'alpha', 'lambda', 'max_speculative_usd'):
        if key in live:
            config[key] = live[key]
    if policy_config and policy_config.get('model'):
        config['model'] = policy_config['model']
    if config['model'] not in config['prices'] and 'deepseek/deepseek-flash' in CONFIG['prices']:
        config['prices'][config['model']] = CONFIG['prices']['deepseek/deepseek-flash']

    return config


def now_ms():
    return int(time.time() * 1000)


def dependence(config, rule):
    return config['dependencies'][rule]


def structural(config, kind):
    if kind == 'router_k_way':
        return 1 / max(2, config['router_k'])
    if kind == 'rare_event_trigger':
        return config['rare_probability']
    return {'always_produces_output': 0.9, 'list_output_variable_length': 0.7,
            'conditional_output': 0.5}[kind]


def observe(row, hit, timestamp, config):
    window = [*row.get('window', []), int(hit)][-WINDOW:]
    until = row.get('drift_until_ms', 0)
    if len(window) == WINDOW and timestamp >= until:
        if sum(window[-100:]) * 5 < 0.8 * sum(window[:-100]):
            until = timestamp + 3_600_000
    return {**row, 's': row.get('s', 0) + int(hit), 'f': row.get('f', 0) + int(not hit),
            'window': window, 'drift_until_ms': until}


def posterior(saved, policy_state, kind, config):
    row = saved.get('types', {}).get(kind, {})
    covered = saved.get('tasks', ())
    for task_id, _, trial_kind, hit, timestamp in policy_state.get(LIVE, ()):
        if trial_kind == kind and task_id not in covered:
            row = observe(row, hit, timestamp, config)
    prior = structural(config, kind)
    a, b = 2 * prior + row.get('s', 0), 2 * (1 - prior) + row.get('f', 0)
    mean = a / (a + b)
    gamma = config['gamma']
    try:
        probability = mean if gamma is None else beta_quantile(gamma, a, b)
    except ArithmeticError:
        probability = 0.0
    return row, mean, probability


def usage_sample(policy_state, model_usage):
    """Update EMA only on new authoritative provider usage, not on policy ticks."""
    previous = policy_state.get('cost_aware.usage', {})
    usage = model_usage.tree.get('authority', {})
    counts = [usage.get('calls', 0), usage.get('input_tokens', 0), usage.get('output_tokens', 0)]
    old = previous.get('counts', [0, 0, 0])
    if counts[0] <= old[0] or counts[1] < old[1] or counts[2] < old[2]:
        return previous if counts[0] >= old[0] else {}
    n, input_delta, output_delta = [x - y for x, y in zip(counts, old)]
    output, input_tokens = output_delta / n, input_delta / n
    old_mean = previous.get('output', output)
    weight = 1 - 0.8 ** n
    delta = output - old_mean
    return {'counts': counts, 'samples': previous.get('samples', 0) + 1,
            'input': (1 - weight) * previous.get('input', input_tokens) + weight * input_tokens,
            'output': old_mean + weight * delta,
            'variance': (1 - weight) * (previous.get('variance', 0.0) + weight * delta * delta)}


def killed(config, model_usage):
    limit = config['max_speculative_usd']
    if limit is None:
        return False
    usage = [model_usage.tree.get(key, {}) for key in ('speculative', 'policy')]
    return any(row.get('cost_missing_calls', 0) for row in usage) or sum(
        row.get('cost_usd', 0) for row in usage) >= limit


def latency(metric, fallback):
    return (metric.get('p50_ms') or fallback * 1000) / 1000


def economics(rule, config, row, mean, probability, usage, tool_latency, inference_load, elapsed=0.0):
    read = latency(tool_latency.get('read', {}), config['read_seconds'])
    model = config['model']
    model_id = model.split('/', 1)[-1] if model else None
    model_seconds = latency(inference_load.get('by_model', {}).get(model_id, {}), config['model_seconds'])
    uncertain = False
    if rule == 'tool_to_model':
        rates = config['prices'].get(model)
        if rates is None:
            return None
        output = usage.get('output', config['output_tokens'])
        input_tokens = usage.get('input', config['input_tokens'])
        cost = input_tokens * rates['input'] + output * rates['output']
        cv = math.sqrt(usage.get('variance', 0)) / max(output, 1)
        uncertain = mean < config['min_probability_for_uncertain_cost'] and (
            usage.get('samples', 0) < config['output_min_samples'] or cv > config['output_cv_limit'])
        saved = min(max(0.0, read - elapsed), model_seconds)
    else:
        cost = config['read_cost']
        saved = min(max(0.0, model_seconds - elapsed), read)
    alpha = min(1, max(0, config['alpha'] - (0.2 if row.get('drift_until_ms', 0) > now_ms() else 0)))
    value = saved * max(0, config['lambda'])
    ev = probability * value - (1 - probability) * cost
    threshold = (1 - alpha) * cost
    low_bound = threshold / (value + cost) if value + cost else 0.0
    return {'margin': ev - threshold, 'cost_usd': cost, 'probability': probability,
            'low_bound': probability < low_bound, 'uncertain_cost': uncertain}
