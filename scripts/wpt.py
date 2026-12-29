#!/usr/bin/env python3
#!/usr/bin/env python3
import argparse, http.server, json, os, re, subprocess, sys, tempfile, threading, time, urllib.parse
from collections import Counter, defaultdict
from pathlib import Path

WPT_ROOT = Path(os.environ.get('WPT_ROOT', str(Path.home() / 'Projects' / 'wpt')))
FOREN_ROOT = Path(__file__).resolve().parent.parent
OUT_DIR = Path(os.environ.get('FOREN_WPT_OUT_DIR', str(Path(tempfile.gettempdir()) / 'foren-wpt')))

REPORT_JS = r"""
(function () {
  var reported = false;
  function writeResults(obj) {
    try {
      var pre = document.createElement('pre');
      pre.id = '__wpt_results';
      pre.textContent = JSON.stringify(obj);
      (document.body || document.documentElement).appendChild(pre);
    } catch (e) {}
  }
  function report(tests, harness_status, asserts) {
    if (reported) return;
    reported = true;
    try {
      var results = [];
      for (var i = 0; i < tests.length; i++) {
        var t = tests[i];
        results.push({
          name: String(t.name),
          status: t.status,
          message: t.message === undefined || t.message === null ? '' : String(t.message).slice(0, 2000),
          stack: t.stack === undefined || t.stack === null ? '' : String(t.stack).slice(0, 1500)
        });
      }
      writeResults({
        status: harness_status ? harness_status.status : -1,
        message: harness_status && harness_status.message ? String(harness_status.message).slice(0, 1000) : '',
        tests: results
      });
    } catch (e) {
      writeResults({status: 1, message: 'report failed: ' + e, tests: []});
    }
  }
  if (typeof add_completion_callback === 'function') {
    add_completion_callback(report);
  } else {
    window.addEventListener('load', function () {
      writeResults({status: 1, message: 'add_completion_callback missing (testharness.js not loaded?)', tests: []});
    });
  }
})();
"""


def parse_meta_scripts(js_text):
    scripts = []
    globals_ = []
    title = ''
    for line in js_text.splitlines()[:60]:
        line = line.strip()
        if not line.startswith('// META:'):
            continue
        body = line[len('// META:'):].strip()
        if body.startswith('script='):
            scripts.append(body[len('script='):].strip())
        elif body.startswith('global='):
            globals_.extend(x.strip() for x in body[len('global='):].split(','))
        elif body.startswith('title='):
            title = body[len('title='):].strip()
    return scripts, globals_, title

def make_wrapper_html(path):
    if path.endswith(('.any.html', '.window.html')):
        if path.endswith('.any.html'):
            js_rel = path[:-5] + '.js'
            kind = 'any'
        else:
            js_rel = path[:-5] + '.js'
            kind = 'window'
        js_path = WPT_ROOT / js_rel.lstrip('/')
        if not js_path.is_file():
            return None
        js_text = js_path.read_text(errors='ignore')
        scripts, globals_, title = parse_meta_scripts(js_text)
        if kind == 'any' and globals_ and 'window' not in globals_:
            return None
        base = path.rsplit('/', 1)[-1][:-5] + '.js'
        parts = ['<!DOCTYPE html>', '<meta charset="utf-8">',
                 f'<title>{title or base}</title>',
                 '<script src="/resources/testharness.js"></script>',
                 '<script src="/resources/testharnessreport.js"></script>']
        for sc in scripts:
            parts.append(f'<script src="{sc}"></script>')
        parts.append(f'<script src="{base}"></script>')
        return '\n'.join(parts) + '\n'
    return None


PORTS = [80, 80]

DOMAINS = {
    '': '127.0.0.1',
    'www': '127.0.0.2',
    'www1': '127.0.0.3',
    'www2': '127.0.0.4',
    'alt': '127.0.0.5',
}
HOSTS = {
    ('', ''): '127.0.0.1',
    ('', 'www'): '127.0.0.2',
    ('', 'www1'): '127.0.0.3',
    ('', 'www2'): '127.0.0.4',
    ('', 'alt'): '127.0.0.5',
    ('alt', ''): '127.0.0.6',
    ('alt', 'www'): '127.0.0.7',
    ('alt', 'www1'): '127.0.0.8',
    ('alt', 'www2'): '127.0.0.9',
    ('', 'nonexistent'): 'nonexistent.invalid',
    ('alt', 'nonexistent'): 'nonexistent.invalid',
}

def sub_value(key, req_path, query):
    key = key.strip()
    if key == 'host':
        return '127.0.0.1'
    if key == 'hostname':
        return '127.0.0.1'
    if key == 'location[scheme]':
        return 'http'
    if key == 'location[host]':
        return '127.0.0.1:%d' % PORTS[0]
    if key == 'location[port]':
        return str(PORTS[0])
    if key == 'location[path]':
        return '/'.join(req_path.split('/')[:-1]) or ''
    m = re.match(r'ports\[([^\]]+)\]\[(\d+)\]$', key)
    if m:
        kind, idx = m.group(1), int(m.group(2))
        if kind == 'http':
            return str(PORTS[idx] if idx < len(PORTS) else PORTS[0])
        if kind == 'https':
            return '443'
        if kind in ('ws', 'wss'):
            return str(PORTS[0]) if kind == 'ws' else '443'
        return '443'
    m = re.match(r'domains\[([^\]]*)\]$', key)
    if m:
        return DOMAINS.get(m.group(1), '127.0.0.1')
    m = re.match(r'hosts\[([^\]]*)\]\[([^\]]*)\]$', key)
    if m:
        return HOSTS.get((m.group(1), m.group(2)), '127.0.0.1')
    m = re.match(r'GET\[([^\]]+)\]$', key)
    if m:
        vals = query.get(m.group(1))
        return vals[0] if vals else ''
    return None

def substitute(text, req_path, query):
    def repl(m):
        v = sub_value(m.group(1), req_path, query)
        return v if v is not None else m.group(0)
    return re.sub(r'\{\{([^{}]+)\}\}', repl, text)

class Handler(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *a, **kw):
        super().__init__(*a, directory=str(WPT_ROOT), **kw)
    def log_message(self, *a):
        pass
    def _serve_bytes(self, body, ctype='text/plain; charset=utf-8', status=200):
        self.send_response(status)
        self.send_header('Content-Type', ctype)
        self.send_header('Content-Length', str(len(body)))
        self.send_header('Cache-Control', 'no-store')
        self.end_headers()
        if self.command != 'HEAD':
            self.wfile.write(body)

    def _serve_dynamic(self):
        split = urllib.parse.urlsplit(self.path)
        path = split.path
        query = urllib.parse.parse_qs(split.query)
        if path == '/resources/testharnessreport.js':
            self._serve_bytes(REPORT_JS.encode(), 'text/javascript; charset=utf-8')
            return True
        wrapper = make_wrapper_html(path)
        if wrapper is not None:
            self._serve_bytes(wrapper.encode(), 'text/html; charset=utf-8')
            return True
        rel = urllib.parse.unquote(path).lstrip('/')
        fpath = (WPT_ROOT / rel)
        try:
            fpath.resolve().relative_to(WPT_ROOT.resolve())
            inside = True
        except Exception:
            inside = False
        if inside and fpath.is_file() and '.sub.' in fpath.name:
            try:
                text = fpath.read_text(encoding='utf-8', errors='replace')
            except Exception:
                return False
            body = substitute(text, path, query).encode('utf-8')
            ctype = 'text/html; charset=utf-8' if fpath.suffix in ('.html', '.htm') else ('text/javascript; charset=utf-8' if fpath.suffix == '.js' else 'text/plain; charset=utf-8')
            self._serve_bytes(body, ctype)
            return True
        return False

    def _serve_range(self):
        rng = self.headers.get('Range')
        if not rng or not rng.startswith('bytes='):
            return False
        split = urllib.parse.urlsplit(self.path)
        rel = urllib.parse.unquote(split.path).lstrip('/')
        fpath = WPT_ROOT / rel
        if not fpath.is_file() or '.sub.' in fpath.name:
            return False
        data = fpath.read_bytes()
        spec = rng[len('bytes='):].split(',')[0].strip()
        if '-' not in spec:
            return False
        a, b = spec.split('-', 1)
        try:
            start = int(a) if a else max(0, len(data) - int(b))
            end = int(b) if (a and b) else len(data) - 1
        except Exception:
            return False
        if start > end or start >= len(data):
            self.send_response(416)
            self.send_header('Content-Range', f'bytes */{len(data)}')
            self.send_header('Content-Length', '0')
            self.end_headers()
            return True
        end = min(end, len(data) - 1)
        chunk = data[start:end + 1]
        self.send_response(206)
        self.send_header('Content-Type', self.guess_type(str(fpath)))
        self.send_header('Content-Range', f'bytes {start}-{end}/{len(data)}')
        self.send_header('Content-Length', str(len(chunk)))
        self.send_header('Cache-Control', 'no-store')
        self.end_headers()
        if self.command != 'HEAD':
            self.wfile.write(chunk)
        return True

    def do_GET(self):
        if self._serve_dynamic():
            return
        if self._serve_range():
            return
        return super().do_GET()

    def do_HEAD(self):
        if self._serve_dynamic():
            return
        if self._serve_range():
            return
        return super().do_HEAD()

    def do_POST(self):
        if self._serve_dynamic():
            return
        return super().do_GET()

    do_PUT = do_POST
    do_PATCH = do_POST
    do_DELETE = do_POST
    do_OPTIONS = do_POST

def select_tests(dirs, match=None, limit=None):
    out = []
    for d in dirs:
        base = WPT_ROOT / d
        if base.is_file():
            cands = [base]
        else:
            cands = sorted(list(base.rglob('*.html')) + list(base.rglob('*.js')))
        for p in cands:
            rel = p.relative_to(WPT_ROOT).as_posix()
            name = p.name
            if name.startswith('.') or '-manual' in name:
                continue
            if '.https.' in name or '.sub.' in name:
                continue
            if '/support/' in rel or rel.startswith('resources/'):
                continue
            try:
                txt = p.read_text(errors='ignore')
            except Exception:
                continue
            if rel.endswith(('.any.js', '.window.js')):
                _, globals_, _ = parse_meta_scripts(txt)
                if rel.endswith('.any.js') and globals_ and 'window' not in globals_:
                    continue
                urltest = rel[:-3] + '.html'
                if match and match not in urltest:
                    continue
                out.append(urltest)
            else:
                if 'testharness.js' not in txt:
                    continue
                if match and match not in rel:
                    continue
                out.append(rel)
            if limit and len(out) >= limit:
                break
        if limit and len(out) >= limit:
            break
    return out

def summarize(results, label, show=None):
    tot = len(results)
    by_cat = Counter()
    sub = Counter()
    fail_msgs = Counter()
    failures = []
    for r in results:
        url = r.get('url', '')
        rel = url.split('/', 3)[3] if url.count('/') >= 3 else url
        if not r.get('loaded'):
            by_cat['load_error'] += 1
            failures.append((rel, 'load_error: ' + str(r.get('error'))[:200]))
            continue
        h = r.get('harness')
        if r.get('timed_out') or not isinstance(h, dict) or h.get('status') is None:
            by_cat['timeout'] += 1
            failures.append((rel, 'timeout (no results)'))
            continue
        tests = h.get('tests') or []
        bad = [t for t in tests if t.get('status') != 0]
        if h.get('status') == 0 and tests and not bad:
            by_cat['pass'] += 1
        else:
            by_cat['fail'] += 1
            reasons = []
            if h.get('status') != 0:
                reasons.append('harness_status=%s %s' % (h.get('status'), h.get('message', '')))
            for t in bad[:5]:
                msg = 'fail: %s :: %s' % (t.get('name'), (t.get('message') or '').strip().replace('\n', ' | ')[:180])
                reasons.append(msg)
                fail_msgs[(t.get('message') or '').strip().split('\n')[0][:140]] += 1
            if not tests:
                reasons.append('no tests reported')
            failures.append((rel, ' ; '.join(reasons)))
        for t in tests:
            st = t.get('status')
            sub[{0: 'pass', 1: 'fail', 2: 'timeout', 3: 'notrun', 4: 'precondition'}.get(st, str(st))] += 1
    print(f"\n=== {label}: {tot} files | " + ', '.join(f"{k}={v}" for k, v in sorted(by_cat.items())) + " ===")
    print("subtests:", dict(sub), "total subtests:", sum(sub.values()))
    if fail_msgs:
        print("top failure messages:")
        for m, c in fail_msgs.most_common(20):
            print(f"  {c:4d}  {m}")
    if show:
        print(f"\n--- failures matching {show!r} ---")
        for rel, why in failures:
            if show in rel:
                print(f"[{rel}] {why[:500]}")
    out = OUT_DIR / f'wpt_results_{label}.json'
    out.write_text(json.dumps(results, indent=1))
    print("saved", out)
    print("\nSample failures (first 30):")
    for rel, why in failures[:30]:
        print(f"  {rel}: {why[:220]}")

def main():
    global WPT_ROOT
    ap = argparse.ArgumentParser()
    ap.add_argument('dirs', nargs='+')
    ap.add_argument('--timeout', type=int, default=2000)
    ap.add_argument('--limit', type=int)
    ap.add_argument('--match')
    ap.add_argument('--show')
    ap.add_argument('--label', default='run')
    ap.add_argument('--reuse-list', action='store_true')
    ap.add_argument('--foren-root', default=str(FOREN_ROOT))
    ap.add_argument('--wpt-root', default=str(WPT_ROOT))
    args = ap.parse_args()
    WPT_ROOT = Path(args.wpt_root)
    if not WPT_ROOT.is_dir():
        sys.exit(f'WPT checkout not found at {WPT_ROOT}; pass --wpt-root or set WPT_ROOT')
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tests = select_tests(args.dirs, args.match, args.limit)
    print(f"selected {len(tests)} testharness html tests")
    if not tests:
        return
    list_path = OUT_DIR / f'wpt_list_{args.label}.txt'
    out_path = OUT_DIR / f'wpt_out_{args.label}.jsonl'
    if out_path.exists():
        out_path.unlink()
    srv = http.server.ThreadingHTTPServer(('0.0.0.0', 0), Handler)
    srv2 = http.server.ThreadingHTTPServer(('0.0.0.0', 0), Handler)
    srv.daemon_threads = True
    srv2.daemon_threads = True
    PORTS[0] = srv.server_address[1]
    PORTS[1] = srv2.server_address[1]
    port = PORTS[0]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    threading.Thread(target=srv2.serve_forever, daemon=True).start()
    list_path.write_text('\n'.join(f'http://127.0.0.1:{port}/' + urllib.parse.quote(t) for t in tests) + '\n')
    env = os.environ.copy()
    env['FOREN_WPT_LIST'] = str(list_path)
    env['FOREN_WPT_OUT'] = str(out_path)
    env['FOREN_WPT_TIMEOUT_MS'] = str(args.timeout)
    log = OUT_DIR / f'wpt_cargo_{args.label}.log'
    t0 = time.time()
    with open(log, 'w') as lf:
        rc = subprocess.run(['cargo', 'test', '-p', 'foren', 'wpt_batch_driver', '--', '--ignored', '--nocapture', '--test-threads=1'],
                            cwd=args.foren_root, env=env, stdout=lf, stderr=subprocess.STDOUT).returncode
    srv.shutdown()
    srv2.shutdown()
    print(f"cargo test rc={rc} in {time.time()-t0:.1f}s (log: {log})")
    results = []
    if out_path.exists():
        for line in out_path.read_text().splitlines():
            line = line.strip()
            if not line.startswith('{'):
                continue
            try:
                results.append(json.loads(line))
            except Exception:
                pass
    if rc != 0 and len(results) < len(tests):
        print("last log lines:")
        print('\n'.join(log.read_text().splitlines()[-20:]))
    summarize(results, args.label, args.show)

if __name__ == '__main__':
    main()
