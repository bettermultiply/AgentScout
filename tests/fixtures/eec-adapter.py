import copy
import json
import socket
import sys
import time

# The adapter process must not be able to create network sockets.
try:
    socket.socket().close()
except PermissionError:
    pass
else:
    raise RuntimeError('adapter socket unexpectedly allowed')

states = {}
for line in sys.stdin:
    req = json.loads(line)
    method, params = req['method'], req['params']
    result = None
    if method == 'describe':
        result = {'tools': ['put', 'get', 'crash', 'hang', 'malformed'], 'network': [
            {'domain': '127.0.0.1', 'method': 'POST', 'path': '/record'},
            {'domain': '127.0.0.1', 'method': 'GET', 'path': '/record', 'read_only': True},
        ]}
    elif method == 'fork':
        states[params['child_state']] = copy.deepcopy(states.get(params['parent_state'], ['', []]))
    elif method == 'discard':
        states.pop(params['state'], None)
    elif method == 'commit':
        state = states[params['state']]
        result = {'commit_ops': list(state[1])}
        state[1].clear()
    elif method == 'simulate':
        state = states[params['state']]
        call = params['invocation']
        if call['kind'] == 'http':
            if call['method'] == 'POST':
                state[0] = bytes(call['body']).decode()
                state[1].append(params['op_id'])
                assert not any(name in ('authorization', 'cookie') for name, _ in call['headers'])
            result = {'status': 202, 'headers': [['x-fixture', 'local']], 'body': list(state[0].encode())}
        else:
            tool = call['tool']
            if tool == 'crash':
                sys.exit(2)
            if tool == 'hang':
                time.sleep(120)
            if tool == 'malformed':
                print('not json', flush=True)
                continue
            if tool == 'put':
                state[0] = call['arguments']['value']
                state[1].append(params['op_id'])
            result = {'value': state[0]}
    print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': result}), flush=True)
