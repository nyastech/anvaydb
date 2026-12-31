#!/usr/bin/env bash
# Takes the server out of an image as a file for Linux without Docker, and tries it on this machine:
#   scripts/release/program.sh IMAGE FILE
# The image was tested before, so these are the tested bytes and no second build.
set -euo pipefail
image="$1" file="$2"
# Asked of the system, so another program on this machine cannot have it for long.
address="127.0.0.1:$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')"
folder="$(mktemp -d)"
container="" server=""
clean_up() {
  [[ -z "${server}" ]] || kill -9 "${server}" 2>/dev/null || true
  [[ -z "${container}" ]] || docker rm -v "${container}" >/dev/null
  rm -rf "${folder:?}"
}
trap clean_up EXIT

container="$(docker create "${image}")"
docker cp "${container}:/usr/local/bin/anvaydb" "${file}"
chmod 755 "${file}"
# A path without a slash would be looked for among the installed programs.
program="$(realpath "${file}")"
"${program}" --version

# Tries what the documentation says: encrypted, with access set up in one step.
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 2 -subj /CN=anvaydb \
  -addext basicConstraints=critical,CA:FALSE -addext subjectAltName=DNS:memory.example \
  -keyout "${folder}/key" -out "${folder}/certificate" 2>/dev/null
echo "anvay_$(openssl rand -hex 32)" >"${folder}/token"
"${program}" serve --data-dir "${folder}/data" --listen "${address}" \
  --tls-cert "${folder}/certificate" --tls-key "${folder}/key" >"${folder}/log" 2>&1 &
server=$!
ready=""
for _ in {1..150}; do
  if "${program}" health --address "${address}" --ca-file "${folder}/certificate" \
    --server-name memory.example 2>/dev/null; then
    ready=yes
    break
  fi
  sleep 0.2
done
[[ -n "${ready}" ]] || { cat "${folder}/log" >&2; echo "[ERROR] the server was not ready" >&2; exit 1; }
"${program}" access --data-dir "${folder}/data" bootstrap --actor agent:prospector \
  --scope org:acme/dept:sales/agent:prospector --action capture,lookup --token-file "${folder}/token"
kill -TERM "${server}"
# Its exit code, so that a stop that fails is an error.
wait "${server}"
server=""
echo "[OK] ${file} works on this machine"
