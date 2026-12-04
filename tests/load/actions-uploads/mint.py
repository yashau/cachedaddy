#!/usr/bin/env python3
"""Test job tokens for the load: mint.py <dir> <repositories> <hours>.

Makes a throwaway RSA issuer key in <dir> (issuer.key, kept out of the repository) unless one is
there, its key set (jwks.json, the server's `jwks_file`) and one runtime-token-shaped JWT a
repository (tokens.json, "r1".."rN": refs/heads/main read and write), signed for the test
issuer https://load-issuer.example.org and valid for <hours>. Needs openssl."""
import base64
import hashlib
import json
import os
import subprocess
import sys
import time

ISSUER = "https://load-issuer.example.org"


def b64(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def main():
    out, repositories, hours = sys.argv[1], int(sys.argv[2]), float(sys.argv[3])
    key = os.path.join(out, "issuer.key")
    if not os.path.exists(key):
        subprocess.run(["openssl", "genrsa", "-out", key, "2048"], check=True, capture_output=True)
        os.chmod(key, 0o600)
    modulus = subprocess.check_output(["openssl", "rsa", "-in", key, "-noout", "-modulus"]).decode()
    n = bytes.fromhex(modulus.strip().split("=", 1)[1])
    kid = hashlib.sha256(n).hexdigest()[:16]
    jwk = {"kty": "RSA", "use": "sig", "alg": "RS256", "kid": kid, "n": b64(n), "e": b64((65537).to_bytes(3, "big"))}
    with open(os.path.join(out, "jwks.json"), "w") as f:
        json.dump({"keys": [jwk]}, f)
    now = int(time.time())
    tokens = {}
    for r in range(1, repositories + 1):
        claims = {
            "ac": json.dumps([{"Scope": "refs/heads/main", "Permission": 3}]),
            "aud": "vso:00000000-0000-0000-0000-%012d" % r,
            "exp": now + int(hours * 3600),
            "iat": now,
            "iss": ISSUER,
            "nbf": now - 300,
            "repository_id": str(1000 + r),
            "repository_owner_id": "1000",
            "scp": "Actions.Results:load:load Actions.GenericRead:00000000-0000-0000-0000-000000000000",
        }
        head = b64(json.dumps({"alg": "RS256", "kid": kid, "typ": "JWT"}).encode())
        body = b64(json.dumps(claims).encode())
        signature = subprocess.run(["openssl", "dgst", "-sha256", "-sign", key], input=f"{head}.{body}".encode(),
                                   capture_output=True, check=True).stdout
        tokens["r%d" % r] = f"{head}.{body}.{b64(signature)}"
    path = os.path.join(out, "tokens.json")
    with open(path, "w") as f:
        json.dump(tokens, f)
    os.chmod(path, 0o600)
    print(ISSUER, kid, len(tokens), "tokens until", time.strftime("%H:%M UTC", time.gmtime(now + int(hours * 3600))))


if __name__ == "__main__":
    main()
