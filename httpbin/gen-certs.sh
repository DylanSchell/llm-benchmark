#!/bin/bash
# Generate the mock-httpbin PKI: a tiny CA plus a leaf cert for httpbin.org.
#
# Why self-signed: the requests tests hardcode https://httpbin.org and requests
# verifies the cert against the URL's hostname, so a public CA (incl. Let's
# Encrypt, which the cluster stack issues per-deployment hostname) can never
# cover a domain we don't control. The mock terminates TLS itself with this
# leaf; exercise containers trust the CA via a baked combined bundle
# (REQUESTS_CA_BUNDLE), which keeps real https (pip mirrors, ...) working.
#
# Committed:  certs/mock-ca.pem          (public; baked into the 6 task images)
#             k8s/httpbin-org-tls-secret.yaml
#                                         (leaf + key inline, on purpose: fake
#                                         service on a fake hostname, nothing
#                                         secret behind it -- do not reuse for
#                                         real keys)
# gitignored: certs/*.key                (working copy; the committed one is
#                                         the stringData in k8s/httpbin-org-tls-secret.yaml)
set -euo pipefail
mkdir -p "$(dirname "$0")/certs"
cd "$(dirname "$0")/certs"

if [[ ! -f mock-ca.pem ]]; then
  openssl req -x509 -newkey rsa:2048 -keyout mock-ca.key -sha256 -days 3650 -nodes \
    -subj "/CN=mock-httpbin CA" \
    -addext "basicConstraints=critical,CA:TRUE" \
    -out mock-ca.pem
fi

openssl req -newkey rsa:2048 -keyout httpbin.org.key -nodes \
  -subj "/CN=httpbin.org" -out httpbin.org.csr
cat > leaf.cnf <<'EOF'
basicConstraints=CA:FALSE
extendedKeyUsage=serverAuth
subjectAltName=DNS:httpbin.org
EOF
openssl x509 -req -in httpbin.org.csr -CA mock-ca.pem -CAkey mock-ca.key \
  -CAcreateserial -days 825 -sha256 -extfile leaf.cnf -out httpbin.org.crt
rm -f httpbin.org.csr
echo "certs ready:"
echo "  certs/mock-ca.pem      -> commit (CA, public; baked into task images)"
echo "  certs/httpbin.org.crt  -> commit-safe (public); image copies crt only"
echo "  certs/httpbin.org.key  -> NEVER commit; gitops Secret for the stand-in ingress"