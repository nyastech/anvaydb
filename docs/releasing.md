# Making a release

1. Set the new version in `Cargo.toml`, `sdk/python/pyproject.toml`, `docs/install.md`, `docs/release-notes.md` and the
   commands below. A test finds one that is left out. Merge that with its evidence.
2. Tag the merged commit of `main`, and push only the tag:

   ```bash
   git fetch origin
   git tag -a v0.1.0-alpha.2 origin/main -m "AnvayDB 0.1.0-alpha.2"
   git push origin v0.1.0-alpha.2
   ```

3. Watch the **Release** workflow. It tests, signs and publishes the images, and drafts the release.
4. **For the first version only:** GitHub makes a new package private, so the last job fails. Open the package
   `anvaydb` of the organization, choose *Package settings*, *Change visibility*, *Public*. That cannot be undone. The
   organization has to allow public packages. Then run the failed job again.
5. Ask somebody to follow [install.md](install.md) on another machine. The guide needs only the image.
6. Publish the draft on the releases page.

If a job fails for another reason, run the failed jobs again. That signs the same images. Do not run all jobs again once
the image has its version: that would build other images, and the workflow refuses to replace a version. Use the next
version instead.
