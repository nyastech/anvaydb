# 0020: One server on a machine of its own

Status: accepted. Tested by V12b in local Docker. **A hosted installation is not tested.**

## Decision
- `deploy/single-host` is an example for real data, with Docker Compose. `compose.yaml` in the root stays a demo.
- **The data is a folder on a disk, bound into the container, and Docker must not make it.** A disk that is not mounted
  would otherwise lead to a new, empty store that looks healthy. A named volume would hide on which disk it is.
- The image is named by its digest and has no default. A restart never changes the version.
- The settings for backups are required. A server without them has to be a choice, made by an empty file.
- Only one address is published, by default only on the machine itself. Metrics are off, since they need no login.
- Access is managed with `docker compose exec` (0019), so no address for administration has to be protected.

## Going back
- A server of release 0.1.0-alpha.1 opens what this version stored, so going back loses nothing. Each cycle of V12b does it.
- That holds only as long as the format stays the same. After a change of the format, the way back is the checkpoint from
  before the upgrade (0014).

## Limits
- One server is one point of failure. There is no replication, so this is not highly available.
- The lock of the data folder keeps a second server away on one machine. It says nothing about copies of the disk, or a
  volume that two machines have at once.
- Encryption of the disk is left to the disk. The server can encrypt requests itself (0022), or a proxy does.
- The measured times are for a few thousand events. Backups and copies take longer the more there is.
- What the example needs on Nyas is described, but not tried. That needs its own approval.
