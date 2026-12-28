# 0017: What a release is

Status: accepted for phase 8.

- **A release is a container image** for amd64 and arm64, with a list of its parts, a `compose.yaml` and checksums.
  There are no separate programs to download: one built against the system libraries of the image would not start on older
  systems, and each way to install needs tests of its own. Building from source stays possible.
- **Only a maintainer starts one,** with a tag. The workflow refuses a tag that is not the version in the code, or not
  a commit of `main` with its evidence.
- **Each image is tested on its own kind of processor** before it gets the name of the version. A version is never
  replaced. The tested images are joined by their digests, so nobody can exchange one in between.
- **Signatures are made by the workflow, without a key** that could be lost or stolen (Sigstore). They say which
  workflow of which repository built the image, and from which tag. They are recorded in a public log.
- **The release stays a draft** until a maintainer publishes it. The image can be downloaded before that, so that it
  can be tried first. The last job follows the whole guide on a new machine, without a login.
- The list of parts comes from Cargo, for exactly the command that builds the image. RocksDB and the other libraries that
  packages bring are in it. The files of the base image are not: it is named by its digest.
- Builds are not reproducible bit by bit. This was not tried.
