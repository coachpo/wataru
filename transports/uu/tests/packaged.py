"""Generate a fresh *test-only* fixed issuer in an isolated Linux test container."""
import json
from pathlib import Path
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from direct import netease_profile


def main():
    directory = Path(sys.argv[1])
    directory.mkdir()
    key, cert = directory / "key.pem", directory / "server.pem"
    subprocess.run(["openssl", "req", "-x509", "-newkey", "ec",
                    "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes",
                    "-keyout", key, "-out", cert, "-days", "1",
                    "-subj", "/CN=offline.invalid", "-addext", "subjectAltName=IP:127.0.0.1",
                    "-addext", "basicConstraints=critical,CA:FALSE"], check=True)
    profile = netease_profile()
    profile["issuer"] = {"https": "https://127.0.0.1:18443"}
    profile["api_ca_pem"] = cert.read_text()
    (directory / "application.json").write_text(json.dumps(profile))


if __name__ == "__main__":
    main()
