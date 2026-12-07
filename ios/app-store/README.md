# iPhone and iPad distribution

The app is version **0.4.0 (4)**, bundle ID `com.coledeterman.CopyBlip`, team `A6GZ8F6PF5`. The intended release is **free**, with **manual release after approval**. Do not submit for App Review as part of build or metadata preparation.

## Submitting 0.4.0 (4)

Build 3 is uploaded but must not ship: it writes image clips to paths chosen by the sending device, and lets an unpaired device on the network make it allocate 24 MiB. Build 4 carries the fixes from the December 2026 security pass, along with the desktop's 0.4.1. It builds for iPhone and iPad simulators with no warnings, and `swift test` passes, including `ios/scripts/interop.sh` against two 0.4.1 desktop agents.

In order:

1. **Test on hardware.** Simulators can't check the camera or the paste prompt. On a real iPhone and iPad, scan an invite QR code, copy in another app and open Carryover, and use Get Latest with Carryover beside another app in Split View.
2. **Desktop 0.4.1.** Reviewers download the companion from `releases/latest`, so it ships first.
   - Build the Linux files on Linux with `desktop/scripts/package-linux.sh`.
   - Install MinGW: `brew install mingw-w64`.
   - On a Windows PC, check that the main window and tray panel respond to clicks. The webviews now accept messages only from their own `about:blank` page.
   - Publish with `desktop/scripts/publish-release.sh --linux DIR "…"`.
   - Optional but recommended: sign the Mac app with a Developer ID and notarize it. Then remove the "Open Anyway" paragraph from `review-notes.txt`.
3. **TestFlight.**
   - Upload with `ios/scripts/prepare-app-store.sh --upload`.
   - In App Store Connect, wait until build 4 has processed, then select it for version 0.4.0 in place of build 3.
   - Run the smoke test under "Before review" on an iPhone and an iPad.
   - Check that a phone running build 4 syncs with a computer running 0.4.0 and one running 0.4.1.
4. **Account steps.** Publish the "Data Not Collected" privacy label, add a review contact, finish the age rating, and accept any agreements. Then submit.

## App Store Connect preparation status

App record: https://appstoreconnect.apple.com/apps/6833283899/distribution/ios/version/inflight

On November 10, 2026, version 0.4.0 build 3 was uploaded, processed successfully and selected for the store version. Internal TestFlight testing is ready. The live listing has the en-US copy, support/marketing/privacy URLs, Utilities and Productivity categories, 4+ age rating, a free price (USA base with automatic regional equalization), availability selected in 175 territories, and manual release. No App Review or external beta review submission was created.

The privacy URL and the App Privacy data-collection label are separate settings. The latter still needs to be published as **Data Not Collected** on Apple's website; API preparation does not publish it. Reviewer instructions remain in `review-notes.txt` until a private contact first name, last name and phone number are provided to Apple. Account-specific declarations or agreements must be checked by the account holder before review.

**Build 3 is already uploaded.** Bump the build number before uploading another binary. Do not rerun upload expecting Apple to replace that build.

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

Verify the saved store record, processed build, price and manual-release choice. Finish the current age-rating questionnaire, App Privacy publication and any account-specific agreements or regional declarations in App Store Connect. Do not guess trader status or accept agreements automatically. Add a real review contact name and phone, then use the prepared reviewer notes. The Mac companion is not notarized yet; those notes disclose its installation flow.

Run a TestFlight smoke test of fresh setup, denied camera/local-network/paste permissions, text/images in both directions, reconnection after a computer restarts, and history deletion on iPhone and iPad. No public accessibility-support claims should be made until separately tested.
