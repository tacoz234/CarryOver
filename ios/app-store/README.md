# iPhone and iPad distribution

The app is version **0.4.5 (10)**, bundle ID `com.coledeterman.CopyBlip`, team `A6GZ8F6PF5`. It's **free**, with **manual release after approval**.

## Status

Version 0.4.0 (build 4) was approved and released in December 2026: https://apps.apple.com/app/id6833283899. App record: https://appstoreconnect.apple.com/apps/6833283899/distribution/ios/version/inflight

Version 0.4.2 (build 5) adds the five new screenshots per device, credits a received clip to the device that copied it (issue #2), and lets invites reach computers over Tailscale (`100.64.0.0/10`). It ships with desktop 0.4.2, which adds who copied each clip to the protocol. Older apps and computers ignore it, so every mix of 0.4.0 to 0.4.2 still syncs.

Version 0.4.3 (build 7) sends images as encrypted binary data, raising the image limit from 16 MB to 100 MB with computers on 0.4.3, and computers now confirm or reject each clip they receive. It ships with desktop 0.4.3; older apps and computers fall back to the 16 MB Base64 format. Build 6 was used on the unmerged `fix-stuck-iphone-sync` branch, so this release skips to 7.

Version 0.4.4 (build 8) accompanies desktop 0.4.4, which improves Tailscale reconnection and failover, persists and exchanges peer local/VPN addresses, adds macOS Local Network permission checks, and fixes Linux tray/reconnection reliability.

Version 0.4.5 (build 10; 9 was only for testing) gets new clips while the app is open and shows its version in Settings. It ships with desktop 0.4.5, the first notarized Mac release. iPhone version 0.4.4 was never uploaded, so this also carries its changes.

To ship a version:

1. **Desktop first.** Reviewers download the companion from `releases/latest`. Build the Linux files on Linux with `desktop/scripts/package-linux.sh`, then publish with `desktop/scripts/publish-release.sh --linux DIR "…"` on the Mac that holds the release key.
2. **Build.** Bump `MARKETING_VERSION` and `CURRENT_PROJECT_VERSION` in both `project.yml` and `project.pbxproj`, then run `ios/scripts/prepare-app-store.sh --upload`. A build number can't be reused.
3. **Store version.** Once the build has processed, select it for the version, fill in What's New, and submit. Screenshots and copy can change only on a version that hasn't been approved.

## Assets

- `metadata.en-US.json`: store copy, URLs, privacy answers and intended settings. This is a preparation file, not a raw App Store Connect API request.
- `review-notes.txt`: steps to review the real local-network workflow with the free computer companion. The app has no account or demo login.
- `screenshots/en-US`: five screenshots for each required size (medium iPhone 1206 × 2622, large iPhone 1320 × 2868, iPad 2064 × 2752), in upload order: a "Copy here. Paste there." graphic, the iPhone or iPad app after receiving a clip, adding a device by QR code, the computer app's device list, and a privacy summary. Upload them in that order: the first three show in search results.
- `screenshots/source`: what makes them. `make.py` renders `slides.html`; `captures/` holds real iOS Simulator captures (iPhone 18 Pro Max and 13-inch iPad Pro, iOS 27.2) and renders of the computer app's own window (`desktop.py`). All use throwaway test groups with sample clips, never production pairing keys or personal clipboard contents. Changing screenshots needs a new App Store version; an approved version's screenshots are locked.
- `ExportOptions.plist`: automatic App Store distribution signing. Private signing keys and API credentials must stay outside the repository.

Public URLs:

- Privacy: https://tacoz234.github.io/CarryOver/privacy.html
- Support: https://tacoz234.github.io/CarryOver/support.html
- Marketing: https://tacoz234.github.io/CarryOver/
- Public support/privacy contact: determantechhelp@gmail.com

## Build and upload

With full Xcode installed and the existing developer account signed in:

```sh
ios/scripts/prepare-app-store.sh
```

This archives Release and exports `ios/build/app-store/export/CopyBlip.ipa`. The build output is ignored by Git. The script sets `DEVELOPER_DIR` only for its process if needed; it does not change the global Xcode selection.

The App Store Connect record is **Carryover: Shared Clipboard**, app ID `6833283899`, primary language English (U.S.), bundle ID `com.coledeterman.CopyBlip`, SKU `carryover-ios`. The installed app continues to display Carryover. Apple's public API cannot create the initial app record; it was created on the website.

Once the record exists:

```sh
ios/scripts/prepare-app-store.sh --upload
```

Uploading does not submit the app for App Review, start external beta review, or release it. Check Apple's processing result before associating the build with a store version. Increase `CURRENT_PROJECT_VERSION` in both `project.yml` and `project.pbxproj` before uploading a different binary under a previously uploaded build number.

## Privacy and encryption

The iOS app uses Apple CryptoKit for ChaChaPoly, HKDF and SHA256 and links no third-party crypto implementation. `ITSAppUsesNonExemptEncryption = NO` declares exemption from encryption documentation; it does not mean there is no encryption. Reassess if dependencies, algorithms or distribution change. Apple's guidance: https://developer.apple.com/documentation/security/complying-with-encryption-export-regulations .

The source privacy manifest declares no tracking or collected data, and UserDefaults reason CA92.1 for the app's own settings. In the App Privacy questionnaire, the prepared answer is **Data Not Collected**: clips, history and peer identity remain on user-paired devices, with no developer-operated backend or analytics. User-initiated support email and GitHub hosting are disclosed separately in the public policy. The privacy manifest does not publish the App Store privacy label by itself.

## Before review (a separate step)

Verify the saved store record, processed build, price and manual-release choice. Finish the current age-rating questionnaire, App Privacy publication and any account-specific agreements or regional declarations in App Store Connect. Do not guess trader status or accept agreements automatically. Add a real review contact name and phone, then use the prepared reviewer notes.

Run a TestFlight smoke test of fresh setup, denied camera/local-network/paste permissions, text/images in both directions, reconnection after a computer restarts, and history deletion on iPhone and iPad. No public accessibility-support claims should be made until separately tested.
