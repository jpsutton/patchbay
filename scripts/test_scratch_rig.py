#!/usr/bin/env python3
"""Self-check for scratch_rig.py's launch isolation: python3 scripts/test_scratch_rig.py"""
import pathlib, sys

sys.path.insert(0, str(pathlib.Path(__file__).parent))
import scratch_rig as rig

# Same vector as claude_auth::tests::keychain_service_matches_claude_code.
assert rig.claude_service("/Users/dfrazer/.claudetvg") == "Claude Code-credentials-986364fc"

live = {
    "HOME": "/Users/u", "PATH": "/usr/bin", "USER": "u",
    "CLAUDE_CONFIG_DIR": "/Users/u/.claudetvg", "CLAUDE_CODE_OAUTH_TOKEN": "t", "CLAUDECODE": "1",
    "ANTHROPIC_API_KEY": "k", "PATCHBAY_MESSAGE_ADDR": "127.0.0.1:1", "PATCHBAY_MESSAGE_TOKEN": "m", "PB_MOCK_URL": "x",
}
env = rig.scratch_env(live)
assert env == {"HOME": "/Users/u", "PATH": "/usr/bin", "USER": "u", "CLAUDE_CONFIG_DIR": str(rig.SCRATCH_CLAUDE)}, env
assert live["CLAUDE_CONFIG_DIR"] == "/Users/u/.claudetvg", "caller's env must not be mutated"
print("scratch_rig self-check: ok")
