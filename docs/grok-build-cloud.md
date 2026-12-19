# Grok Build Cloud

Use this connection for remote coding work. Grok Build controls the agent loop and executes commands without asking Patchbay for individual approvals. A run can incur charges, change files and push commits. Check the code and the target before sending a prompt.

## Connect from the desktop

1. Connect the repository in [Grok Build](https://docs.grok.com/build/agents-window/cloud-agent). Choose a repository and branch you can safely let an agent change.
2. Open **Settings → Coding agents → Grok Build Cloud** in Patchbay. Enter a Grok Build user API key and select **Connect**. Patchbay checks model access and stores the credential in the system vault.
3. Enter the HTTPS repository URL without credentials and a branch name or full commit SHA. Choose a model and execution target, then save the defaults.

| Target | Setup |
| --- | --- |
| Managed cloud | Grok Build supplies the VM. |
| Named machine | Register [My Machines](https://docs.grok.com/build/agents-window/cloud-agent/self-hosted/my-machines) under your personal account, check that the repository matches and enter the machine name. |
| Worker pool | Have a pool operator register [workers](https://docs.grok.com/build/agents-window/cloud-agent/self-hosted/pool) and grant access. Enter the exact pool name. |

Patchbay sends one repository per job. It never substitutes a managed VM when a named target fails. Worker registration, capacity, software and network policy remain with the operator. [Self-hosted execution](https://docs.grok.com/build/agents-window/cloud-agent/self-hosted) still sends context to Grok, including file excerpts, command output and potentially screenshots.

## Run a Code session

Select **Grok Build Cloud** in the new session dialog on this computer. The local folder groups the session in Patchbay. Grok starts from the remote ref, so unpushed edits in that folder are absent. Check the repository, starting ref, model and target at the first prompt. New defaults apply to new sessions.

Send plain text and wait for the turn to finish before sending a follow-up. Patchbay requests a separate branch with automatic PR creation off. Branch information belongs to the entire remote agent and can include work from previous turns. Inspect the pushed commits and run your own checks before merging.

- **Stop** requests cancellation of the current remote run. Confirm the resulting status before assuming work stopped.
- **Detach** or closing Patchbay leaves the remote job running. Reopen the session on its original desktop and reconnect to resume watching.
- If dispatch was interrupted before Grok returned IDs, check Grok Build before starting another job. Patchbay avoids retrying an uncertain submission.
- Replacing or disconnecting a key can prevent access to existing jobs through Patchbay. Finish or cancel them first. Disconnecting does not cancel remote work.

## Delegate from Patchbay's built-in agent

After saving the connection, start a local Patchbay session and ask it to delegate a bounded change. Review the destination and instructions in the desktop approval card. Keep the returned job ID for follow-ups in that session. The five tools are `cloud_agent_start`, `cloud_agent_status`, `cloud_agent_followup`, `cloud_agent_result` and `cloud_agent_cancel`. Each operation requires approval. Team workers, forked agents and unattended jobs cannot use them.

The integration uses the [Cloud Agents v1 API](https://docs.grok.com/build/agents-window/cloud-agent/api/endpoints), currently in public beta. It is a separate connection from the local Grok Build CLI, Cursor CLI and Chat model providers.

## API host

The credential is sent only to `https://api.cursor.com` (the Cloud Agents API that serves Grok Build Cloud),
over https, without redirects. A unit test pins this host. Provider commands cannot read, replace or delete the
credential: provider ids are limited to existing providers or plain tokens without a dot, so they never name its keychain account.
Output from the remote agent reaches the model inside an untrusted-data envelope and the cloud tools are withheld
from forks and subagents.
