# macOS releases keep one code identity

**Decided 2026-12-26.** Sign the released macOS binary with a Developer ID
Application certificate, the hardened runtime, a secure timestamp and the fixed
identifier `io.github.niieani.agent-sessions`, and notarize it before publication.

Rust's linker gives each build an ad-hoc signature. Its identity is the build's
hash, so macOS treats every release as a new program and asks again for access
to removable volumes and the local network. On an unattended Mac nobody answers.
With a Developer ID signature, macOS recognizes the program by its identifier
and team, which are the same in every release.

**Rejected**: making Pull avoid external drives. It hides one prompt by skipping
work the user asked for, and leaves the local-network prompt in place.

**Consequences**: the identifier and team must never change, because each change
makes every installed copy ask again. Renewing the certificate within the team
is safe. The program runs without entitlements; add one only for a proven
failure. Credentials are confined to a release job that neither checks out the
repository nor executes the binary. Source builds keep the ad-hoc signature.
