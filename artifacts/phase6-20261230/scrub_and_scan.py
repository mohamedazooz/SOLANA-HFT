#!/usr/bin/env python3
import re
from pathlib import Path
ART = Path(__file__).resolve().parent

def scrub(t):
    t = re.sub(r"https?://[^\s\"'\])}>,]+", lambda m: m.group(0).split("://")[0] + "://" + m.group(0).split("://", 1)[-1].split("/")[0], t)
    t = re.sub(r"wss?://[^\s\"'\])}>,]+", lambda m: "wss://" + m.group(0).split("://", 1)[-1].split("/")[0], t)
    t = re.sub(r"(api[-_]?key[=:\s])[^\s\"'&,}]+", r"\1<redacted>", t, flags=re.I)
    t = re.sub(r"sk_[A-Za-z0-9_\-]+", "<redacted>", t)
    return t

for name in ["runD-diag-sync1500.stdout.log", "runD-diag-sync1500.stderr.log", "runD-diag-sync1500-report.json"]:
    p = ART / name
    raw = p.read_bytes()
    enc = "utf-16" if raw[:2] in (b"\xff\xfe", b"\xfe\xff") else "utf-8"
    p.write_text(scrub(raw.decode(enc, "ignore")), encoding="utf-8")
    print(name, "scrubbed from", enc)

pats = [r"api-key=[^<\s]+", r"api_key=[^<\s]+", r"sk_[A-Za-z0-9_\-]{8,}", r"BEGIN (RSA |EC |OPENSSH )?PRIVATE KEY", r"Bearer [A-Za-z0-9_\-\.]{10,}"]
hits = []
for p in ART.rglob("*"):
    if p.is_file() and p.name != "scrub_and_scan.py":
        t = p.read_text(encoding="utf-8", errors="ignore")
        for i, pat in enumerate(pats):
            for m in re.finditer(pat, t):
                if "<redacted>" in m.group(0):
                    continue
                hits.append((p.name, i))
print("secret_scan_hits_total", len(hits), hits[:20])
