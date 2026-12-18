# mock-httpbin: stdlib-only httpbin mock for hermetic SWE-bench requests runs.
# See README.md for the PKI/trust model and cluster wiring.
FROM python:3.12-slim
COPY mock_httpbin.py /opt/mock-httpbin/mock_httpbin.py
COPY certs/httpbin.org.crt /opt/mock-httpbin/certs/cert.pem
# The leaf KEY is never baked: in-cluster the ingress terminates TLS with the
# self-signed secret (k8s/ingress.yaml), so the pod runs plain HTTP on 8080 and
# needs no key at all. For local direct-TLS use, mount the key from
# gen-certs.sh at /opt/mock-httpbin/certs/key.pem and run port 443 instead:
# mock_httpbin.py sniffs HTTP+TLS on one port when certs are present.
EXPOSE 8080
CMD ["python3", "/opt/mock-httpbin/mock_httpbin.py", "8080"]