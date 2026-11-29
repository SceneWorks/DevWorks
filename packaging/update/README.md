# DevWorks desktop update signatures

Use the existing Developer ID and notarization process on the signing Mac and the Azure Artifact Signing workflow on Windows. The update signing workflow runs after platform signing, on protected DevWorks `main`. It signs the manifest for each OS and CPU target using the same DevWorks release key.

## Build with the release public key

Set the GitHub repository variable `DEVWORKS_RELEASE_PUBLIC_KEY` to the 64 lowercase hex digits of the Ed25519 public key. The signer compares this value against its signing key.

For a Windows build of the signed DevWorks Test binaries, set the **Embed the public release identity** input. The workflow supplies `DEVWORKS_RELEASE_PUBLIC_KEYS` and pins `DEVWORKS_WINDOWS_SIGNING_PROFILE_OID` to the existing Azure profile. Use the native managed Windows layout (a stable `DevWorks.exe`, `current`, and `versions/<digest>`) to qualify automatic update. The flat test MSI qualifies native packaging and provides the signed binaries. On the Mac signing host, set `DEVWORKS_RELEASE_PUBLIC_KEYS` to the same value and `DEVWORKS_SIGNING_TEAM` to the Apple Developer ID Team ID. Set `DEVWORKS_RELEASE_BUILD` to the full approved source commit when building. Use the same source commit and version for the Mac and Windows packages.

## Prepare the draft

1. Create a draft GitHub Release in SceneWorks/DevWorks with the full approved SHA as the target and a tag matching the desktop version, such as `v1.2.3`. Record the numeric release ID. Use the prerelease setting for a prerelease version.
2. Use the existing platform signing receipt and native verification to check the exact candidate on each target. On macOS, verify the Developer ID signature and stapled notarization of the app from the signed DMG. Use the app directory as the update image. On Windows, verify the MSI and version's binaries against the Azure signing receipt. The update image is the contents of one signed version directory, including its desktop and helper, without the stable launcher, `current` file, or installer metadata. Use the desktop app's `--release-evidence` output on that native host after verification. Save the output as UTF-8 JSON.
3. Run the preparation command from the reviewed DevWorks workflow source for each approved target. Use a new output directory per target.

   ```sh
   python3 -I tools/ci/devworks-update-manifest.py prepare \
     --release-id "$release_id" --tag "$tag" --source "$source_sha" \
     --image "$signed_image_directory" --evidence "$evidence_file" \
     --output "$output_directory"
   ```

   The command prints the target and approved manifest SHA-256. Upload that target's `.bundle` and `.manifest.json` to the draft alongside the normal installers. Record the printed digest after confirming the expected image, source, and platform signing. Use at least one Mac target and one Windows target. Include each Mac or Windows update target staged on this release.

## Sign the manifest assets

Run **DevWorks update manifest signing** on protected `main` with the draft ID, tag, source SHA, and a JSON object mapping each target triple to its approved manifest digest. The workflow reads the draft by ID. It checks the approved manifest digests, verifies the full bundle and each embedded file, and signs in a separate job with no platform build inputs or candidate execution. Use the `devworks-update-signing` GitHub environment with a branch policy restricted to `main`. Set its `DEVWORKS_RELEASE_MANIFEST_KEY` secret to the DevWorks Ed25519 private key in PKCS#8 PEM format. Keep the key recoverable in the release owner's approved private store.

Download the `signed-devworks-manifests` artifact for the successful attempt. Its receipt records the draft ID, tag, build, approved hashes and exact GitHub asset IDs. Before attaching the `.manifest.sig` files, verify the recorded manifest and bundle asset IDs and hashes against the draft. Re-run `inspect-draft` with the same inputs in a new directory if you need to recheck the full bytes or compare receipts. If any asset was replaced, revalidate and sign the new draft inputs. Leave the verified `.bundle` and `.manifest.json` files in place and attach only the corresponding `.manifest.sig` files. The release owner publishes the draft manually.
