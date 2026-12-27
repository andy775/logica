# ADR 0025: The DLA's firmware has releases of its own, and Logica says when there is a newer one

Status: proposed (December 2026). The design, the pull requests and the tests are in
[#436](https://github.com/felix-homelab/logica/issues/436).

## Context

ADR 0019 let a release of Logica carry the DLA firmware package, the MCU firmware and the FPGA
design in one file. Every new firmware or gateware then needs a new Logica, also when nothing in
Logica changed. The maintainer decided on 2026-12-27 that Logica does not carry it. Logica says when
GitHub has a newer version of Logica, of the DLA's bootloader or of its firmware package, and can
download the package.

An installed Logica therefore has to judge releases that did not exist when it was built.

## Decision

**Releases**

- **The package is released under its own tag, `dla-firmware-vX.Y.Z`**, signed, on a commit of
  `main`, by a workflow of its own. It is never the repository's latest release, which Logica's
  own update follows. Its changelog is `firmware/application/CHANGELOG.md`.
- **The draft that was tested is what is published.** There is no promotion of a candidate and no
  committed record of an approved package. A draft that fails its tests is not published, and its
  number is not used again. `-rc.N` is possible, as a pre-release, when other people should test.
- **Tests count for an image by its SHA-256.** When both images of a build equal the tested ones,
  and the bootloader is the same, a short recheck from the draft is enough. Otherwise all tests run
  again.
- **Each release has a description**, `logica-dla32-X.Y.Z.json`, with a `schema` number: model,
  the Logica and bootloader versions it needs, size and SHA-256 of the package, what is new.
- **The maintainer signs the description** with the SSH key that signs the tags
  (`ssh-keygen -Y sign`, namespace `logica-dla-firmware`), after the tests and after checking the
  build attestation. The signature is the approval.

**Logica**

- **The check is in the main process**, beside Logica's own update check, not in the engine: it is
  upkeep of the app, and the engine has no HTTP client. It reads the public list of releases at most
  once a day by itself, or when the person asks. The setting "Check for updates" switches it off. It
  sends nothing about the person or the analyser.
- **It tells releases apart by their tags** and ignores drafts, pre-releases and tags of any other
  form.
- **A package is downloaded when the person asks**, and used only when the signature, the tag, the
  size and the SHA-256 are right. A description that asks for a newer Logica, or has a `schema` this
  one does not know, leads to "Update Logica first".
- **Installing is unchanged** (ADR 0016): the dialog shows the plan, the person confirms each time,
  and MCP cannot do it. "Choose a file…" stays, and checks no signature.
- **For the bootloader there is only a notice with a link.** Replacing it is not safe against a
  power cut. The notice needs an analyser that waits in our bootloader with a checksum the driver
  knows: a running analyser does not say which bootloader it has.

## What this changes

| Record | Change |
|---|---|
| 0016 | A firmware file can also be one that Logica downloaded |
| 0017 | The bootloader is no longer the only part with releases of its own |
| 0019 | The package does not come with the app; downloading it and checking a signature, both rejected there, are decided here. The build server, its gate and its approval stay |
| 0022 | The tag's name is settled, and the package has its own changelog. A notice compares version numbers; an analyser with a higher number gets none, and the dialog still offers the release |

## Rejected

| Option | Why not |
|---|---|
| Logica carries the package | Every firmware needs a new Logica |
| A check in the engine | An HTTP client and TLS as new dependencies, for something agents have no use for |
| An index file on `main` | A pull request more per release, and it can disagree with the releases |
| Only a SHA-256 in the release | Shows a broken download, not a swapped file |
| Checking GitHub's attestation in the app | A Sigstore library and its trust roots in the app; the maintainer checks it before signing instead |
| A download button for the bootloader | A power cut at the wrong moment means opening the case |

## Consequences

- Firmware and gateware can be released without a release of Logica. Logica 0.3.0 can install such a
  package through "Choose a file…", without a notice.
- Each firmware release costs the maintainer a signed tag, an approval, a signature and the
  publishing.
- **The signature protects the package, not Logica.** Logica's own updates are not signed, so
  whoever takes over the repository could ship a changed Logica.
- A lost key needs a release of Logica with a new public key.
- The description is a format that installed copies read. Fields may be added; anything else needs a
  new `schema`, which older copies answer with "Update Logica first".
- Marking a release as a pre-release withdraws it from every app at its next check.
- The list holds the newest 100 releases. A firmware release older than that is no longer found.
