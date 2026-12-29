# V01b: release files and the install guide

| Case | Action | Required outcome |
|---|---|---|
| V01b-01 | Run the commands of `docs/install.md` as they are written, but for the signature | Each succeeds; a stored event is found, also after a restart; nothing is left |
| V01b-02 | Look for the packages whose source files the server in the image names | Each is in the list of parts, with its version |
| V01b-03 | Compare the tag with the versions in the code, the guide, the notes and the Python client | A release with any other version is refused |
| V01b-04 | Make the files of a release twice | They are the same, and the checksums are theirs |
| V01b-05 | Compare the guide with the release workflow | It checks the signature of this workflow, for this version |

The workflow itself runs only for a tag. It tests each image before it gets a name, and checks the signature with the
command of the guide.
