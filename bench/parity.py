#!/usr/bin/env python3
"""Send identical traffic to a Go and a Rust mailhook and diff their API output.

usage: parity.py GO_BINARY RUST_BINARY
Starts both on spare ports, so it can run beside a normal daemon.
"""
import json, os, signal, smtplib, subprocess, sys, tempfile, time, urllib.request

GO, RS = sys.argv[1], sys.argv[2]
HERE = os.path.dirname(os.path.abspath(__file__))
LOADGEN_MAIL = open(os.path.join(HERE, "loadgen", "main.go")).read().split("const mailBody = `")[1].split("`")[0]

MAILS = [
    LOADGEN_MAIL,
    "From: =?iso-8859-1?q?Syst=E8me?= <noreply@example.fr>\nTo: zoe@example.fr\n"
    "Subject: =?iso-8859-1?q?V=E9rification?=\nContent-Type: text/plain; charset=ISO-8859-1\n"
    "Content-Transfer-Encoding: quoted-printable\n\nBonjour Zo=EB, votre code est : 384021\n",
    "From: billing@shop.test\nTo: dave@example.com\nSubject: Invoice\nMIME-Version: 1.0\n"
    'Content-Type: multipart/mixed; boundary="OUT"\n\n--OUT\nContent-Type: multipart/related; boundary="REL"\n\n'
    '--REL\nContent-Type: multipart/alternative; boundary="ALT"\n\n--ALT\nContent-Type: text/plain; charset=utf-8\n\n'
    "Pay at https://shop.test/pay/42\n--ALT\nContent-Type: text/html; charset=utf-8\nContent-Transfer-Encoding: base64\n\n"
    "PHA+PGltZyBzcmM9ImNpZDpsb2dvQHNob3AiPiA8YSBocmVmPSJodHRwczovL3Nob3AudGVzdC9w\nYXkvNDIiPlBheSBub3c8L2E+PC9wPg==\n"
    "--ALT--\n--REL\nContent-Type: image/png\nContent-ID: <logo@shop>\nContent-Transfer-Encoding: base64\n\niVBORw0KGgo=\n"
    '--REL--\n--OUT\nContent-Type: application/pdf; name="inv.pdf"\nContent-Disposition: attachment; filename="inv.pdf"\n'
    "Content-Transfer-Encoding: base64\n\nJVBERi0xLjQ=\n--OUT--\n",
    "just some text with code 555123\n",
    "Subject: =?utf-8?b?w4lsw6h2ZQ==?= =?utf-8?q?_test?=\nX-Multi: a\nX-Multi: b\n"
    "Content-Type: text/html\n\n<p>Hi&nbsp;<a href='https://x.test/a?b=1&amp;c=2'>go</a> code 7788</p>\n",
]

HOOKS = [  # method, path, content-type, body
    ("POST", "/sms/send", "application/json", '{"to":"+94771234567","body":"Your OTP is 482913"}'),
    ("POST", "/twilio", "application/x-www-form-urlencoded", "To=%2B9477&From=%2B1500&Body=Your+code+is+582014"),
    ("POST", "/xml", "text/xml", "<Envelope><Body><To>+9477</To><Message>Login code 246810</Message></Body></Envelope>"),
    ("PUT", "/event?x=1&to=555", "application/json", '{"event":"user.created","data":{"url":"https:\\/\\/a.test\\/x"}}'),
    ("GET", "/q?to=94771234567&msg=Your%20code%20is%20901122", "", ""),
    ("DELETE", "/api/items/7", "text/plain", "plain body 123456"),
    ("POST", "/mocked/x", "application/json", '{"text":"hi"}'),
]


def http(port, method, path, body=None, ctype=None):
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=body.encode() if body else None, method=method)
    if ctype:
        req.add_header("Content-Type", ctype)
    try:
        with urllib.request.urlopen(req) as r:
            return r.status, dict(r.headers), r.read()
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers), e.read()


def start(binary, base):
    d = tempfile.mkdtemp()
    env = dict(os.environ, MAILHOOK_DIR=d)
    p = subprocess.Popen([binary, "serve", "--smtp", str(base), "--hook", str(base + 1), "--api", str(base + 2)],
                         env=env, stderr=subprocess.DEVNULL)
    for _ in range(100):
        try:
            if http(base + 2, "GET", "/healthz")[0] == 200:
                return p
        except OSError:
            time.sleep(0.05)
    sys.exit(f"{binary} did not start")


VOLATILE = {"id", "time", "created", "remote", "rule"}


def scrub(v):
    if isinstance(v, dict):
        return {k: scrub(x) for k, x in v.items() if k not in VOLATILE and k not in ("User-Agent", "Content-Length", "Accept-Encoding", "Connection")}
    if isinstance(v, list):
        return [scrub(x) for x in v]
    return v


def run(binary, base):
    p = start(binary, base)
    out = {}
    try:
        status, _, body = http(base + 2, "POST", "/rule", json.dumps({"method": "POST", "path": "/mocked/*", "status": 201, "body": '{"ok":true}', "headers": {"X-Test": "1"}}), "application/json")
        out["rule_create"] = (status, scrub(json.loads(body)))
        out["rule_bad"] = http(base + 2, "POST", "/rule", '{"method":"GET"}', "application/json")[:1]
        for m in MAILS:
            with smtplib.SMTP("127.0.0.1", base) as s:
                s.sendmail("from@x.test", ["to@x.test", "bcc@x.test"], m.replace("\n", "\r\n").encode("latin-1", "replace") if "iso-8859-1" in m else m.encode())
        resp = []
        for method, path, ct, body in HOOKS:
            status, hdrs, rbody = http(base + 1, method, path, body or None, ct or None)
            resp.append((status, hdrs.get("Content-Type"), hdrs.get("X-Test"), scrub(json.loads(rbody)) if rbody.startswith(b"{") else rbody.decode()))
        out["hook_responses"] = resp
        out["mail"] = scrub(json.loads(http(base + 2, "GET", "/mail")[2]))
        out["hook"] = scrub(json.loads(http(base + 2, "GET", "/hook")[2]))
        out["rule"] = scrub(json.loads(http(base + 2, "GET", "/rule")[2]))
        mails = json.loads(http(base + 2, "GET", "/mail")[2])
        inv = mails[2]["id"]
        st, h, b = http(base + 2, "GET", f"/mail/{inv}/part/1?download")
        out["part"] = (st, h.get("Content-Type"), h.get("Content-Disposition"), h.get("Content-Security-Policy"), b.decode())
        st, h, b = http(base + 2, "GET", f"/mail/{inv}/eml")
        out["eml"] = (st, h.get("Content-Type"), len(b))
        out["missing"] = [http(base + 2, "GET", "/mail/nope")[0], http(base + 2, "DELETE", "/hook/nope")[0], http(base + 2, "GET", "/nope")[0], http(base + 2, "POST", "/mail")[0]]
        out["ui"] = http(base + 2, "GET", "/")[2].count(b"7790") + http(base + 2, "GET", "/")[2].count(f":{base + 1}".encode())
    finally:
        p.send_signal(signal.SIGTERM)
        p.wait()
    return out


go, rs = run(GO, 17725), run(RS, 18725)
go["ui"] = rs["ui"] = None  # ports differ by design
diffs = [k for k in go if json.dumps(go[k], sort_keys=True) != json.dumps(rs[k], sort_keys=True)]
for k in diffs:
    print(f"--- {k}\n go: {json.dumps(go[k], sort_keys=True)[:2000]}\n rs: {json.dumps(rs[k], sort_keys=True)[:2000]}")
print(f"{len(go) - len(diffs)}/{len(go)} sections identical")
sys.exit(1 if diffs else 0)
