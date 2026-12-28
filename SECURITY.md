# Security

bloodbox runs code that isn't trusted, but it is an experiment. AI tools reviewed it. No person has done a
security review yet, so don't use it for anything that matters.

## Report a problem

Please don't open a public issue for a way out of a sandbox, a leaked secret or a way around the network rules.
Use **Security > Report a vulnerability** in this repository instead, or if that isn't there, open an issue that
only asks for a private contact.

## What should hold

With the Firecracker backend, code in a sandbox should not be able to:

- reach the server, other sandboxes or a private network
- read files or memory of the server or of another sandbox
- see the value of a secret, or reach a host outside `allow_hosts`
- keep the server or other sandboxes from working

The Docker backend doesn't promise any of this. Anyone with the API key controls everything, and the server isn't
made to be shared by people who don't trust each other.

Only the newest version gets fixes.
