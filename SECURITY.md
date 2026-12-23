# Security

Please report a fault in private: open the [Security tab](https://github.com/safzanpirani/machand/security) of this repository and choose "Report a vulnerability". Do not open a public issue for it.

Say which version you used and what somebody could do with the fault. Steps that show it help most.

These count as faults:

- a program of another user, or a sandboxed app, that gets an answer from the daemon,
- a step that reaches another app or window than the one named in the request,
- a way to change the installed app or its signature without your user's rights.

Programs of your own user can send requests to machand. That is how it is meant, and the README says so.

Fixes go into the newest version only.
