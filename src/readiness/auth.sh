# Status commands run only on the candidate, without a terminal or input.
# Never use a version as proof or let a command print directly to hc.
codex_status() {
  reply=$("$1" login status </dev/null 2>&1)
  case "$?:$reply" in
    *[Ee]xpired*) echo expired ;;
    *:'Not logged in'*) echo signed_out ;;
    0:'Logged in using ChatGPT'|0:'Logged in using an API key'|0:'Logged in using an API key - '*) echo signed_in ;;
    *) echo unverified ;;
  esac
}

claude_status() {
  reply=$("$1" auth status --json </dev/null)
  code=$?
  case "$code:$reply" in
    1:[Ss]ession\ expired*|1:[Tt]oken\ expired*) echo expired; return ;;
  esac
  # Use an isolated JSON parser when available. Only a top-level boolean
  # counts. In particular neither an e-mail nor the string "true" is a login.
  if hp_find_python; then
    flag=$(printf '%s' "$reply" | "$hp_python" -I -S -c '
import json, sys
data = json.load(sys.stdin)
value = data.get("loggedIn")
if data.get("expired") is True or "expired" in str(data.get("error", "")).lower():
    print("expired")
elif value is True and not data.get("error"):
    print("yes")
elif value is False:
    print("no")
') || flag=
  else
    # Without Python accept only the CLI's flat status object with the
    # known leading field. Fail closed on ambiguous or truncated data.
    case "$code:$reply" in
      1:*[Ee]xpired*) echo expired; return ;;
      *'}') ;;
      *) echo unverified; return ;;
    esac
    flag=$(printf '%s\n' "$reply" | awk 'BEGIN{RS=","}
      {
        gsub(/^[[:space:]]+|[[:space:]]+$/, "")
        if (closed) bad=1
        closed=sub(/[[:space:]]*[}]$/, "")
      }
      NR==1 {
        if ($0 ~ /^[{][[:space:]]*"loggedIn"[[:space:]]*:[[:space:]]*true$/) status="yes"
        if ($0 ~ /^[{][[:space:]]*"loggedIn"[[:space:]]*:[[:space:]]*false$/) status="no"
        next
      }
      /^"expired"[[:space:]]*:[[:space:]]*true$/ { status="expired"; next }
      /^"(loggedIn|error)"/ { bad=1 }
      !/^"[a-zA-Z0-9_]+"[[:space:]]*:[[:space:]]*("[^"\\]*"|true|false|null)$/ { bad=1 }
      END { if (closed && !bad) print status }')
  fi
  case "$code:$flag" in
    0:yes) echo signed_in ;;
    *:no) echo signed_out ;;
    *:expired) echo expired ;;
    *) echo unverified ;;
  esac
}

# AGP 0.3 selects independently for Claude and Codex. Its status includes
# private account data. Only a fixed state word may leave this machine.
agp_status() {
  hp_find_python || { echo unverified; return; }
  case "$1" in /*) ;; *) echo unverified; return ;; esac
  "$hp_python" -I -S -c '
import json, os, shutil, subprocess, sys, time
def check():
    provider = sys.argv[2]
    if not shutil.which(provider):
        return "missing"
    if any(os.getenv(k) for k in (
        ("ANTHROPIC_API_KEY","ANTHROPIC_AUTH_TOKEN","ANTHROPIC_BASE_URL","CLAUDE_CODE_USE_BEDROCK",
         "CLAUDE_CODE_USE_VERTEX","CLAUDE_CODE_USE_FOUNDRY") if provider == "claude"
        else ("CODEX_API_KEY","OPENAI_API_KEY","OPENAI_BASE_URL")
    )):
        return "unverified"
    output = subprocess.check_output([sys.argv[1],"status","--json"], stdin=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL, timeout=1.8)
    if len(output) > 1024*1024:
        return "unverified"
    status = json.loads(output)
    views = [v for v in status["views"] if v["identity"]["tool"] == provider and v["in_pool"] is True]
    if not views:
        return "signed_out"
    chosen = status["picks"][provider]["chosen"]
    if not isinstance(chosen, str) or not chosen:
        return "unverified"
    selected, = [v for v in views if v["profile_id"] == chosen]
    token = selected["token"]
    if token == "Missing":
        return "signed_out"
    # AGP keeps an idle account usable. It is still logged in, and its next
    # run renews the access token that ran out.
    if isinstance(token, dict) and set(token) == {"Expired"}:
        return "signed_in" if selected["usable"] is True and selected["limited"] is None else "expired"
    if not isinstance(token, dict) or set(token) != {"Valid"}:
        return "unverified"
    if selected["usable"] is not True or selected["limited"] is not None:
        return "unverified"
    expiry = token["Valid"]["expires_at"]
    if type(expiry) is not int:
        return "unverified"
    return "signed_in" if expiry > time.time() else "expired"
try:
    result = check()
except Exception:
    result = "unverified"
sys.stdout.buffer.write((result + "\n").encode())
' "$1" "$2" </dev/null || echo unverified
}
