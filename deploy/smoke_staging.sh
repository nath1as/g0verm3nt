#!/usr/bin/env bash
set -euo pipefail

GATEWAY_URL="${GATEWAY_URL:-http://127.0.0.1:8090}"
GATEWAY_URL="${GATEWAY_URL%/}"
AGD_API_KEY="${AGD_API_KEY:-}"

if [[ -z "${AGD_API_KEY}" ]]; then
  echo "error: AGD_API_KEY must be set to a valid staging tenant bearer key" >&2
  exit 2
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

require_status() {
  local expected="$1"
  local actual="$2"
  local label="$3"
  if [[ "${actual}" != "${expected}" ]]; then
    echo "FAIL [${label}]: expected HTTP ${expected}, got HTTP ${actual}" >&2
    return 1
  fi
}

assert_header_ci() {
  local headers_file="$1"
  local name="$2"
  local expected="$3"
  local label="$4"
  if ! grep -iqE "^${name}:[[:space:]]*${expected}[[:space:]]*$" <(tr -d '\r' < "${headers_file}"); then
    echo "FAIL [${label}]: missing header '${name}: ${expected}'" >&2
    cat "${headers_file}" >&2
    return 1
  fi
}

echo "==> Staging smoke check against ${GATEWAY_URL}"

# 1. GET /health -> 200
HEALTH_BODY="${TMP_DIR}/health.body"
HEALTH_CODE="$(curl -sS -o "${HEALTH_BODY}" -w '%{http_code}' "${GATEWAY_URL}/health")"
require_status "200" "${HEALTH_CODE}" "GET /health"
echo "PASS [GET /health]: HTTP 200 ($(cat "${HEALTH_BODY}"))"

# 2. GET /v1/models -> 200 with X-Agd-Zdr: enforced and X-Agd-Training: disabled
MODELS_HDR="${TMP_DIR}/models.hdr"
MODELS_BODY="${TMP_DIR}/models.body"
MODELS_CODE="$(curl -sS -D "${MODELS_HDR}" -o "${MODELS_BODY}" -w '%{http_code}' \
  -H "Authorization: Bearer ${AGD_API_KEY}" \
  "${GATEWAY_URL}/v1/models")"
require_status "200" "${MODELS_CODE}" "GET /v1/models"
assert_header_ci "${MODELS_HDR}" "X-Agd-Zdr" "enforced" "GET /v1/models"
assert_header_ci "${MODELS_HDR}" "X-Agd-Training" "disabled" "GET /v1/models"
echo "PASS [GET /v1/models]: HTTP 200, X-Agd-Zdr: enforced, X-Agd-Training: disabled"

# 3. POST /v1/chat/completions (stream: false, Rust gcd spec) -> 200 with X-Agd-Zero-Token-Hit: true
GCD_NONSTREAM_REQ='{"model":"qwen4-35b-a3b","stream":false,"messages":[{"role":"user","content":"#[test] fn t_gcd() { assert_eq!(gcd(12, 18), 6); assert_eq!(gcd(7, 5), 1); assert_eq!(gcd(0, 9), 9); }"}]}'
CHAT_HDR="${TMP_DIR}/chat.hdr"
CHAT_BODY="${TMP_DIR}/chat.body"
CHAT_CODE="$(curl -sS -D "${CHAT_HDR}" -o "${CHAT_BODY}" -w '%{http_code}' \
  -H "Authorization: Bearer ${AGD_API_KEY}" \
  -H "Content-Type: application/json" \
  -d "${GCD_NONSTREAM_REQ}" \
  "${GATEWAY_URL}/v1/chat/completions")"
require_status "200" "${CHAT_CODE}" "POST /v1/chat/completions (stream=false)"
assert_header_ci "${CHAT_HDR}" "X-Agd-Zdr" "enforced" "POST /v1/chat/completions (stream=false)"
assert_header_ci "${CHAT_HDR}" "X-Agd-Training" "disabled" "POST /v1/chat/completions (stream=false)"
assert_header_ci "${CHAT_HDR}" "X-Agd-Zero-Token-Hit" "true" "POST /v1/chat/completions (stream=false)"
if ! grep -q "pub fn gcd" "${CHAT_BODY}"; then
  echo "FAIL [POST /v1/chat/completions (stream=false)]: expected synthesized 'pub fn gcd' in body" >&2
  cat "${CHAT_BODY}" >&2
  exit 1
fi
echo "PASS [POST /v1/chat/completions (stream=false)]: HTTP 200, X-Agd-Zero-Token-Hit: true"

# 4. POST /v1/chat/completions (stream: true, Rust gcd spec) -> 200 SSE containing data: [DONE]
GCD_STREAM_REQ='{"model":"qwen4-35b-a3b","stream":true,"messages":[{"role":"user","content":"#[test] fn t_gcd() { assert_eq!(gcd(12, 18), 6); assert_eq!(gcd(7, 5), 1); assert_eq!(gcd(0, 9), 9); }"}]}'
SSE_HDR="${TMP_DIR}/sse.hdr"
SSE_BODY="${TMP_DIR}/sse.body"
SSE_CODE="$(curl -sS -N -D "${SSE_HDR}" -o "${SSE_BODY}" -w '%{http_code}' \
  -H "Authorization: Bearer ${AGD_API_KEY}" \
  -H "Content-Type: application/json" \
  -d "${GCD_STREAM_REQ}" \
  "${GATEWAY_URL}/v1/chat/completions")"
require_status "200" "${SSE_CODE}" "POST /v1/chat/completions (stream=true)"
if ! grep -qF "data: [DONE]" "${SSE_BODY}"; then
  echo "FAIL [POST /v1/chat/completions (stream=true)]: missing 'data: [DONE]' SSE terminator" >&2
  cat "${SSE_BODY}" >&2
  exit 1
fi
echo "PASS [POST /v1/chat/completions (stream=true)]: HTTP 200 SSE with data: [DONE]"

# 5. POST /v1/shared/public_motifs/poison -> 405 (read-only shared pool check)
POISON_BODY="${TMP_DIR}/poison.body"
POISON_CODE="$(curl -sS -o "${POISON_BODY}" -w '%{http_code}' \
  -X POST \
  -H "Authorization: Bearer ${AGD_API_KEY}" \
  -H "Content-Type: application/json" \
  -d '{"value":"poison"}' \
  "${GATEWAY_URL}/v1/shared/public_motifs/poison")"
require_status "405" "${POISON_CODE}" "POST /v1/shared/public_motifs/poison"
echo "PASS [POST /v1/shared/public_motifs/poison]: HTTP 405 (read-only shared pool enforced)"

echo "ALL STAGING SMOKE CHECKS PASSED"
