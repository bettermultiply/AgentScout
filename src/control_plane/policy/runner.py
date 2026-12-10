# Shared by the control plane and Instrumentation. Policy source is trusted.
import ast
import copy
import importlib
import importlib.abc
import importlib.util
import inspect
import math
import os
import queue
import sys
import threading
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


def load_binding(binding, tree):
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
    signature = inspect.signature(function)
    signature.bind({}, policy_config={}, capabilities=None)
    if inspect.iscoroutinefunction(function) or inspect.isgeneratorfunction(function):
        raise TypeError("async and generator entries are not supported")
    return function, binding["policy_config"]



# Keep Policy prints, including native stdout writes, away from the protocol.
_output = os.fdopen(os.dup(1), 'wb', buffering=0)
os.dup2(2, 1)
_write_lock = threading.Lock()


def send(message):
    encoded = json.dumps(message, allow_nan=False, separators=(',', ':')).encode()
    if len(encoded) > LIMIT:
        raise ValueError('Policy response exceeds size limit')
    frame = len(encoded).to_bytes(4, 'big') + encoded
    with _write_lock:
        while frame:
            frame = frame[_output.write(frame):]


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
    load_error = None
    try:
        if MANIFEST['python'] and sys.version != MANIFEST['python']:
            raise RuntimeError('compiled Policy Python version mismatch')
        sources = MANIFEST['files']
        trees = check_sources(sources)
        sys.meta_path.insert(0, Sources(sources))
        for decision, binding in MANIFEST['decisions'].items():
            try:
                entries[decision] = load_binding(binding, trees[binding["file"]])
            except Exception as error:
                raise ValueError(f'{decision} binding: {error}') from error
    except BaseException as error:
        load_error = str(error)

    def evaluate(request, replies):
        request_id = request['request_id']
        capabilities = Capabilities(request_id, replies) if request.get('capabilities') else None
        try:
            if load_error is not None:
                raise ValueError(load_error)
            if request.get('check'):
                result = sys.version
            else:
                function, config = entries[request['decision']]
                # Each request owns its data and configuration.
                result = function(request['data'], policy_config=copy.deepcopy(config), capabilities=capabilities)
            if hasattr(result, 'to_dict') and callable(result.to_dict):
                result = result.to_dict()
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

    while line := sys.stdin.buffer.readline(LIMIT + 1):
        if len(line) > LIMIT or not line.endswith(b'\n'):
            raise ValueError('Policy input exceeds size limit')
        request = json.loads(line)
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
