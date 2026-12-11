# Shared by the control plane and Instrumentation. Policy source is trusted.
import ast
import copy
import enum
import importlib
import importlib.abc
import importlib.util
import inspect
import math
import os
import queue
import sys
import threading
import types
import typing
from collections.abc import Mapping, Sequence
from concurrent.futures import ThreadPoolExecutor

LIMIT = 8 * 1024 * 1024


class Sources(importlib.abc.MetaPathFinder, importlib.abc.SourceLoader):
    def __init__(self, sources):
        self.sources = sources

    def find_spec(self, fullname, path=None, target=None):
        stem = fullname.replace(".", "/")
        package = stem + "/__init__.py"
        filename = package if package in self.sources else stem + ".py"
        if filename not in self.sources:
            return None
        if fullname.split(".")[0] in sys.stdlib_module_names:
            raise ImportError("Policy module shadows Python standard library: " + fullname)
        return importlib.util.spec_from_loader(fullname, self, is_package=filename == package)

    def get_filename(self, fullname):
        stem = fullname.replace(".", "/")
        package = stem + "/__init__.py"
        return "/policy/" + (package if package in self.sources else stem + ".py")

    def get_data(self, path):
        if not path.startswith("/policy/") or path[8:] not in self.sources:
            raise OSError("undeclared Policy data: " + path)
        return self.sources[path[8:]].encode("utf-8")

    def get_resource_reader(self, fullname):
        # pkgutil.get_data uses get_data; importlib.resources is not yet supported.
        return None


def json_value(value, depth=0):
    if depth > 32:
        raise ValueError("result nesting exceeds 32")
    if value is None or type(value) in (str, bool):
        return
    if type(value) is int and -(2**63) <= value < 2**63:
        return
    if type(value) is float and math.isfinite(value):
        return
    if type(value) is list:
        for item in value:
            json_value(item, depth + 1)
        return
    if type(value) is dict and all(type(key) is str for key in value):
        for item in value.values():
            json_value(item, depth + 1)
        return
    raise TypeError("result must contain only JSON values with bounded integers")


def check_sources(sources):
    trees = {}
    for filename, source in sources.items():
        if not filename.endswith('.py'):
            continue
        parts = filename.split('/')
        if parts[0].removesuffix('.py') in sys.stdlib_module_names:
            raise ValueError(f'Policy module shadows Python standard library: {filename}')
        for index in range(1, len(parts)):
            if '/'.join(parts[:index]) + '/__init__.py' not in sources:
                raise ValueError(f'missing declared __init__.py for {filename}')
        trees[filename] = ast.parse(source, filename='/policy/' + filename)
    return trees


def _normalize_union(tp):
    origin = typing.get_origin(tp)
    if origin in (typing.Union, types.UnionType):
        return set(typing.get_args(tp))
    return {tp}


def _types_compatible(hint, expected):
    if hint == expected:
        return True
    if expected is typing.Any:
        return hint is typing.Any
    hint_union = _normalize_union(hint)
    exp_union = _normalize_union(expected)
    if len(hint_union) > 1 or len(exp_union) > 1:
        if (type(None) in hint_union) != (type(None) in exp_union):
            return False
        h_non_none = [t for t in hint_union if t is not type(None)]
        e_non_none = [t for t in exp_union if t is not type(None)]
        return len(h_non_none) == len(e_non_none) and all(
            any(_types_compatible(h, e) for e in e_non_none) for h in h_non_none
        )

    h_origin = typing.get_origin(hint) or hint
    e_origin = typing.get_origin(expected) or expected
    h_args = typing.get_args(hint)
    e_args = typing.get_args(expected)

    def _is_seq(tp):
        return tp in (list, tuple, Sequence) or (isinstance(tp, type) and issubclass(tp, Sequence) and tp not in (str, bytes))

    def _is_map(tp):
        return tp in (dict, Mapping) or (isinstance(tp, type) and issubclass(tp, Mapping))

    if _is_seq(h_origin) and _is_seq(e_origin):
        if not h_args and not e_args:
            return True
        if len(h_args) == 1 and len(e_args) == 1:
            return _types_compatible(h_args[0], e_args[0])
        if h_origin is tuple and len(h_args) == 2 and h_args[1] is Ellipsis and len(e_args) == 1:
            return _types_compatible(h_args[0], e_args[0])
        return False

    if _is_map(h_origin) and _is_map(e_origin):
        if not h_args and not e_args:
            return True
        # e.g. PerBranch[T] has 1 type arg (value type with str key) while Mapping[str, T] has 2.
        if len(e_args) == 1 and len(h_args) == 2 and h_args[0] is str:
            return _types_compatible(h_args[1], e_args[0])
        if len(h_args) == 1 and len(e_args) == 2 and e_args[0] is str:
            return _types_compatible(h_args[0], e_args[1])
        return len(h_args) == 2 and len(e_args) == 2 and all(
            _types_compatible(ha, ea) for ha, ea in zip(h_args, e_args)
        )

    return False


def load_binding(decision_route, binding, tree, schema_mod):
    decision = decision_route.rsplit('/', 1)[-1]
    functions = [node for node in tree.body if isinstance(node, ast.FunctionDef)
                 and node.name == binding['function'] and not node.decorator_list]
    if len(functions) != 1:
        raise ValueError('entry must be one top-level undecorated synchronous function')
    module_name = binding["file"][:-3].replace("/", ".")
    if module_name.endswith(".__init__"):
        module_name = module_name[:-9]
    module = importlib.import_module(module_name)
    function = getattr(module, binding["function"])
    if not inspect.isfunction(function) or function.__module__ != module_name:
        raise TypeError("entry is not a function defined in the declared module")
    if inspect.iscoroutinefunction(function) or inspect.isgeneratorfunction(function):
        raise TypeError("async and generator entries are not supported")

    signature = inspect.signature(function)
    allowed = schema_mod._DECISION_ALLOWED_PARAMS.get(decision)
    if allowed is None:
        raise ValueError(f'unknown decision: {decision}')

    param_names = []
    for name, param in signature.parameters.items():
        if param.kind in (inspect.Parameter.VAR_POSITIONAL, inspect.Parameter.VAR_KEYWORD, inspect.Parameter.POSITIONAL_ONLY):
            raise TypeError(f"parameter '{name}' uses unsupported kind {param.kind.name}")
        if name not in allowed:
            raise ValueError(f"parameter '{name}' is not allowed for {decision}")
        param_names.append(name)

    hints = typing.get_type_hints(function, localns=vars(module), include_extras=False)
    for name in param_names:
        if name not in hints:
            continue
        expected = schema_mod._DECISION_PARAM_OVERRIDES.get(
            (decision, name), schema_mod._PARAM_TYPES.get(name)
        )
        if expected is not None and not _types_compatible(hints[name], expected):
            raise TypeError(
                f"parameter '{name}' type annotation {hints[name]!r} does not match expected {expected!r}"
            )

    return decision, function, binding["policy_config"], param_names


# Keep Policy prints, including native stdout writes, away from the protocol.
_input = sys.stdin.buffer
_output = os.fdopen(os.dup(1), 'wb', buffering=0)
os.dup2(2, 1)
_write_lock = threading.Lock()


def _read_exact(stream, size):
    chunks = []
    remaining = size
    while remaining > 0:
        chunk = stream.read(remaining)
        if not chunk:
            if not chunks:
                return b''
            raise EOFError('unexpected EOF reading Policy frame')
        chunks.append(chunk)
        remaining -= len(chunk)
    return b''.join(chunks)


def _read_message(stream):
    header = _read_exact(stream, 4)
    if not header:
        return None
    size = int.from_bytes(header, 'big')
    if size > LIMIT:
        raise ValueError('Policy input exceeds size limit')
    payload = _read_exact(stream, size)
    return json.loads(payload)


def send(message):
    encoded = json.dumps(message, allow_nan=False, separators=(',', ':')).encode()
    if len(encoded) > LIMIT:
        raise ValueError('Policy response exceeds size limit')
    frame = len(encoded).to_bytes(4, 'big') + encoded
    with _write_lock:
        while frame:
            frame = frame[_output.write(frame):]


def _serialize_result(value):
    if hasattr(value, 'to_dict') and callable(value.to_dict):
        return _serialize_result(value.to_dict())
    if isinstance(value, enum.Enum):
        return value.value
    if isinstance(value, (list, tuple)):
        return [_serialize_result(item) for item in value]
    if isinstance(value, dict):
        return {k: _serialize_result(v) for k, v in value.items()}
    return value


class Capabilities:
    def __init__(self, request_id, replies):
        self.request_id = request_id
        self.replies = replies
        self.active = True
        self.owner = threading.get_ident()

    def _call(self, capability, request):
        if not self.active or self.owner != threading.get_ident():
            raise PermissionError('Policy capability expired')
        send({'type': 'capability', 'request_id': self.request_id,
              'capability': capability, 'request': request})
        reply = self.replies.get()
        if reply['type'] == 'cancel':
            raise RuntimeError('Policy evaluation cancelled')
        if 'error' in reply:
            raise RuntimeError(reply['error'])
        return reply['response']

    def model_complete(self, request):
        return self._call('model_complete', request)

    def record_read(self, key):
        return self._call('record_read', {'key': key})

    def record_write(self, key, value):
        json_value(value)
        return self._call('record_write', {'key': key, 'value': value})

    def record_delete(self, key):
        return self._call('record_delete', {'key': key})

    def record_list(self, prefix=None):
        return self._call('record_list', {'prefix': prefix})


def main():
    pending = {}
    lock = threading.Lock()
    local = ThreadPoolExecutor(max_workers=4)
    model = ThreadPoolExecutor(max_workers=16)
    entries = {}
    schema_mod = None
    load_error = None
    try:
        if MANIFEST['python'] and sys.version != MANIFEST['python']:
            raise RuntimeError('compiled Policy Python version mismatch')
        sources = MANIFEST['files']
        trees = check_sources(sources)
        sys.meta_path.insert(0, Sources(sources))
        schema_mod = importlib.import_module('ascout_policy._schema')
        for decision_route, binding in MANIFEST['decisions'].items():
            try:
                entries[decision_route] = load_binding(
                    decision_route, binding, trees[binding["file"]], schema_mod
                )
            except Exception as error:
                raise ValueError(f'{decision_route} binding: {error}') from error
    except BaseException as error:
        load_error = str(error)

    def evaluate(request, replies):
        request_id = request['request_id']
        capabilities = Capabilities(request_id, replies) if request.get('capabilities') else None
        try:
            if load_error is not None:
                raise ValueError(load_error)
            if request.get('check'):
                result = {
                    'version': sys.version,
                    'signatures': {
                        route: entry[3] for route, entry in entries.items()
                    },
                }
            else:
                decision, function, config, param_names = entries[request['decision']]
                data = request['data']
                kwargs = {}
                for name in param_names:
                    if name == 'policy_config':
                        kwargs[name] = copy.deepcopy(config)
                    elif name == 'capabilities':
                        kwargs[name] = capabilities
                    else:
                        kwargs[name] = schema_mod._unpack_param(decision, name, data)
                result = function(**kwargs)
            result = _serialize_result(result)
            json_value(result)
            send({'type': 'result', 'request_id': request_id, 'result': result})
        except BaseException as error:
            send({'type': 'error', 'request_id': request_id,
                  'error': f'{type(error).__name__}: {error}'[:4096]})
        finally:
            if capabilities is not None:
                capabilities.active = False
            with lock:
                pending.pop(request_id, None)

    while (request := _read_message(_input)) is not None:
        request_id = request['request_id']
        kind = request.get('type')
        with lock:
            if kind in ('capability_result', 'cancel'):
                if request_id in pending:
                    replies, future, _ = pending[request_id]
                    if kind == 'cancel' and future.cancel():
                        pending.pop(request_id)
                    else:
                        replies.put(request)
                continue
            granted = bool(request.get('capabilities'))
            if sum(entry[2] == granted for entry in pending.values()) >= 32:
                send({'type': 'error', 'request_id': request_id, 'error': 'Policy capacity reached'})
                continue
            replies = queue.SimpleQueue()
            executor = model if granted else local
            pending[request_id] = (replies, executor.submit(evaluate, request, replies), granted)
    # EOF means the host is gone, including when running under Node.
    os._exit(0)


if __name__ == '__main__':
    main()
