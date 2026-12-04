#!/usr/bin/env python3
"""A test issuer for the Actions cache's job-token validator, made at run time: an RSA key (never
committed, never reused), its public key set for the cache's `jwks_file`, and runtime tokens with
the claims the validator reads (crates/cachedaddy-auth-github), signed with it.

Usage: mint.py <dir> <issuer URL> <owner id> <repositories> <hours>
Writes <dir>/issuer.key (0600), <dir>/jwks.json and <dir>/tokens.json (0600): one token for each
of <repositories> repositories on two branches each (main and a feature branch that may read
main's entries), valid for <hours> hours. Needs openssl.
"""

import base64
import hashlib
import json
import os
import subprocess
import sys
import time


def b64(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def main():
    out, issuer, owner, repos, hours = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4]), float(sys.argv[5])
    key = os.path.join(out, "issuer.key")
    old = os.umask(0o077)
    subprocess.run(["openssl", "genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out", key],
                   check=True, capture_output=True)
    modulus = subprocess.check_output(["openssl", "rsa", "-in", key, "-noout", "-modulus"]).decode().strip()
    n = bytes.fromhex(modulus.split("=", 1)[1])
    kid = hashlib.sha256(n).hexdigest()[:16]
    os.umask(old)
    jwks = {"keys": [{"kty": "RSA", "use": "sig", "alg": "RS256", "kid": kid, "n": b64(n),
                      "e": b64((65537).to_bytes(3, "big"))}]}
    with open(os.path.join(out, "jwks.json"), "w") as f:
        json.dump(jwks, f)
    now = int(time.time())
    tokens = {}
    for r in range(1, repos + 1):
        for ref in ("refs/heads/main", "refs/heads/feature"):
            scopes = [{"Scope": ref, "Permission": 3}]
            if ref != "refs/heads/main":
                scopes.append({"Scope": "refs/heads/main", "Permission": 1})
            claims = {
                "IdentityTypeClaim": "System:ServiceIdentity",
                "ac": json.dumps(scopes),
                "acsl": "10",
                "aud": "vso:00000000-0000-0000-0000-0000000000%02x" % r,
                "exp": now + int(hours * 3600),
                "iat": now,
                "iss": issuer,
                "nbf": now - 300,
                "repository_id": str(owner * 100 + r),
                "repository_owner_id": str(owner),
                "repository_visibility": "private",
                "runner_type": "self-hosted",
                "scp": "Actions.Results:a:b Actions.GenericRead:00000000-0000-0000-0000-000000000000",
            }
            head = b64(json.dumps({"alg": "RS256", "kid": kid, "typ": "JWT"}).encode())
            body = b64(json.dumps(claims).encode())
            sig = subprocess.run(["openssl", "dgst", "-sha256", "-sign", key], input=("%s.%s" % (head, body)).encode(),
                                 capture_output=True, check=True).stdout
            tokens["r%d-%s" % (r, ref.rsplit("/", 1)[1])] = "%s.%s.%s" % (head, body, b64(sig))
    path = os.path.join(out, "tokens.json")
    with open(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as f:
        json.dump(tokens, f)
    print("issuer %s, key %s, %d tokens valid for %g h" % (issuer, kid, len(tokens), hours))


if __name__ == "__main__":
    main()
