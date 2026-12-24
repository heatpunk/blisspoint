#!/usr/bin/env python3
"""privacy-scan: block operator-identifying leaks before they land in a repo.

BLOCK: operator name (pattern built from parts so this file never self-matches),
       bech32 (bc1...) addresses with a VALID checksum, the board MAC, common
       token prefixes (ghp_, github_pat_, AKIA, PRIVATE KEY).
WARN (non-blocking): RFC1918 internal IPs.

Usage:
  python3 tools/privacy-scan.py            # scan all tracked files
  python3 tools/privacy-scan.py --staged   # scan staged files
  python3 tools/privacy-scan.py --stdin    # filenames on stdin (hook mode)
"""
import os, re, subprocess, sys

_name  = re.compile(r"\b" + ("Mar" + "cus") + r"\b", re.IGNORECASE)
_c1    = re.compile("c1" + "sound", re.IGNORECASE)
_email = re.compile(("marcusfr" + "isk52") + r"@\S+", re.IGNORECASE)
_mac   = re.compile("0c:df:" + "11:20:a2:f6", re.IGNORECASE)
_token = re.compile(r"(ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|AKIA[0-9A-Z]{16}|-----BEGIN [A-Z ]*PRIVATE KEY-----)")
_ip    = re.compile(r"\b(192\.168|10\.\d{1,3}|172\.(1[6-9]|2\d|3[01]))\.\d{1,3}\.\d{1,3}\b")
_bc1   = re.compile(r"bc1[a-z0-9]{25,60}")

_CHARSET = "qpzry9x8gf2tvdw0s3jn54khce6mua7l"
_GEN = [0x3b6a57b2, 0x26505e3c, 0x1ea1c919, 0x3d42330a, 0xdd2f9f2a]

def _polymod(values):
    chk = 1
    for v in values:
        b = chk >> 25
        chk = (chk & 0x1ffffff) << 5 ^ v
        for i in range(5):
            chk ^= _GEN[i] if (b >> i) & 1 else 0
    return chk

def bc1_valid(addr):
    a = addr.lower()
    p = a.rfind("1")
    if p < 1 or p + 7 > len(a) or a[:p] != "bc":
        return False
    vals = []
    for ch in a[p + 1:]:
        if ch not in _CHARSET:
            return False
        vals.append(_CHARSET.index(ch))
    hrp = [ord(x) >> 5 for x in a[:p]] + [0] + [ord(x) & 31 for x in a[:p]]
    return _polymod(hrp + vals) == 1

def scan(paths):
    blocked, warned = [], []
    for path in paths:
        if not os.path.isfile(path):
            continue
        try:
            with open(path, "rb") as f:
                data = f.read()
        except OSError:
            continue
        if b"\x00" in data[:8192]:
            continue
        text = data.decode("utf-8", "ignore")
        for n, line in enumerate(text.splitlines(), 1):
            if _name.search(line) or _c1.search(line) or _email.search(line) or _mac.search(line) or _token.search(line):
                blocked.append(f"{path}:{n}")
            elif _bc1.search(line):
                for m in _bc1.finditer(line):
                    if bc1_valid(m.group(0)):
                        blocked.append(f"{path}:{n}: valid bech32 address")
                        break
            elif _ip.search(line):
                warned.append(f"{path}:{n}")
    return blocked, warned

def main():
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    os.chdir(root)
    if "--stdin" in sys.argv:
        files = [l.strip() for l in sys.stdin.read().splitlines() if l.strip()]
    elif "--staged" in sys.argv:
        files = subprocess.run(["git", "diff", "--cached", "--name-only", "--diff-filter=ACM"],
                               capture_output=True, text=True).stdout.splitlines()
    else:
        files = subprocess.run(["git", "ls-files"], capture_output=True, text=True).stdout.splitlines()
    blocked, warned = scan(files)
    for w in warned[:10]:
        print(f"WARN internal IP in {w}")
    if len(warned) > 10:
        print(f"WARN ... {len(warned) - 10} more internal-IP lines")
    for b in blocked:
        print(f"BLOCK {b}")
    if blocked:
        print(f"privacy scan: {len(blocked)} blocked hit(s) - remove operator identifiers before committing.")
        return 1
    print(f"privacy scan: clean ({len(files)} files)")
    return 0

if __name__ == "__main__":
    sys.exit(main())
