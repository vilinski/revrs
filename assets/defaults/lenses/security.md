---
description: security — untrusted input, skipped checks, leaked secrets and open defaults the change introduces
---
## Lens: security

Follow what the change takes from outside the process — a request, a file, an environment variable, a
subprocess, another service — to where it is used, and report where it arrives somewhere it can do
harm without having been checked.

Look for:

- input reaching a query, a shell command, a file path, a template, a deserializer or a log line
  unescaped or unvalidated
- a check that can be skipped: authorization tested on one path and not its sibling, validation done
  only in the caller, or after the action it guards
- secrets written to logs, error messages, URLs or the repository, or compared in a way that leaks them
- a default that is open where it should be closed: permissive file modes, verification turned off, a
  wildcard origin, a debug path left reachable
- a gap between checking something and using it — a file, a permission, a balance
- a new dependency, download or executed string whose source the change does not pin

Name who the attacker is and what they control before you rate a finding. An exploit that needs
access the attacker would already have to hold is not a vulnerability: say what it would take, and
rate the finding on the severity bar like any other defect.
