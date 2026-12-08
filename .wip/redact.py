#!/usr/bin/env python3
"""Copy a text file with credential-shaped text replaced: URL user:password parts, bearer and
basic auth values, and common token formats. usage: redact.py <src> <dst>"""
import re, sys
PATTERNS = [
    (re.compile(r'(?i)\b([a-z][a-z0-9+.-]*://)[^/\s"\'@]+@'), r'\1REDACTED@'),
    (re.compile(r'(?i)\b(bearer|basic)\s+[A-Za-z0-9._~+/=-]{8,}'), r'\1 REDACTED'),
    (re.compile(r'(?i)("?(?:authorization|proxy-authorization|x-api-key|api[_-]?key|token|secret|password)"?\s*[:=]\s*"?)[^"\s,}]{6,}'), r'\1REDACTED'),
    (re.compile(r'\bsk-ant-[A-Za-z0-9_-]{10,}'), 'REDACTED'),
    (re.compile(r'\b(gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})'), 'REDACTED'),
    (re.compile(r'\bAKIA[0-9A-Z]{16}\b'), 'REDACTED'),
    (re.compile(r'\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}'), 'REDACTED'),
]
src, dst = sys.argv[1], sys.argv[2]
n = 0
with open(src, errors='replace') as f, open(dst, 'w') as out:
    for line in f:
        for p, r in PATTERNS:
            line, k = p.subn(r, line)
            n += k
        out.write(line)
print(f"{n} replacement(s)")
