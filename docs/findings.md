# Findings

Last updated 2026-10-30, tested on macOS 27.2. There was no Xcode, iPhone or Windows machine available.

## Tested

- **Sync between two agent processes works.** They found each other over mDNS in about 1.25 seconds. Clips arrived in about 200 ms, including emoji and 500 KB of text. These runs used private pasteboards.
- **The real macOS clipboard works in both directions.**
- **Clips marked concealed are not synced**, which is what password managers rely on.
- **Bad input is handled.** Random bytes sent to the port don't stop the agent, and devices in other groups get nothing.

## macOS clipboard permission

Per the macOS 27 SDK (`NSPasteboard.h`), reading the general clipboard from code asks the user by default, and System Settings can set Always Allow or Always Deny for each app. Checking `changeCount` doesn't read contents, so the agent only reads after a change.

This Mac reports `alwaysAllow`, even for a brand new binary started outside T3 Code, so the alert has never been seen here. Another Mac may behave differently.

## Mac as a bridge to iPhone: unresolved

The idea is that writing to the Mac's clipboard lets Universal Clipboard carry it to the iPhone, so the iPhone needs no app.

- One write was advertised over Handoff. About 200 ms later a nearby device requested the types over Rapport, and the system logged the item as resumed on another device.
- Every later write in the logged runs reached the Handoff daemon but wasn't advertised. Plain `pbcopy` behaved the same as Carryover, so Carryover's writes aren't the cause. The reason is unknown.
- The logs redact the device's identity, so it may not have been an iPhone.

To settle it, write to the clipboard on the Mac and paste on the iPhone:

```sh
swiftc spikes/mac-bridge/probe.swift -o /tmp/copyblip-probe
/tmp/copyblip-probe write "copyblip test" --hold 60
```

Try several times with both devices awake and unlocked. The probe restores the previous clipboard when it ends.

## iPhone app (open the app to sync)

The Mac bridge failed when tried with a real iPhone on 2026-10-30: the Mac never advertised the write, and nothing arrived. The app takes a different approach. Opening it sends the iPhone clipboard if it changed, and otherwise fetches the latest clip.

Tested in the iOS 27.2 Simulator against a real agent:

- Mac copy, then opening the app: the text lands on the iPhone clipboard.
- Opening again with nothing new: shows "Up to date" and doesn't rewrite the clipboard.
- iPhone copy, then opening the app: the read was refused, because the headless Simulator can't show the "Allow Paste" prompt. The app explains how to allow it and leaves the unsent copy alone.
- The Swift networking code passes interop tests against two live agents. This covers sending, fetching, rejecting a wrong group, and Bonjour discovery.

On a real iPhone 17 Pro (2026-11-02):

- iPhone to Mac works through Carryover. The agent logged the clip from the phone.
- Mac to iPhone worked, but Universal Clipboard carried it, because the Mac and iPhone share an Apple account. The app then sent the same text back, which is harmless. The fetch path still needs a check with Handoff turned off.
- Reported as slow, with pop-ups. Remembered addresses are now tried right away instead of after the 1–3 second network search. (Since 2026-11-10 the search still runs alongside them; see below.)

On a Windows PC, Mac mini and iPhone (2026-11-10):

- An iPhone copy reached the Mac mini but never the PC, though both computers were running and connected to each other. Two things combined:
  - The phone skipped the network search whenever a remembered address answered, and then remembered only the addresses that answered. One sync while the PC was restarting dropped the PC for good, so the phone only ever reached the Mac.
  - The Mac already had the text, most likely through Universal Clipboard while the PC was restarting. It didn't rewrite it, which is right, but it didn't forward it either, so the PC never got it.
- Now the phone always searches too, and keeps older addresses next to new ones. Computers forward clips even when they already have the content.
- Once the agent stopped, the app blamed the pairing code. It now only does that when the encryption check fails.

## Still needs an iPhone and Xcode

1. Does a Back Tap Shortcut read and send the clipboard without a paste prompt or opening the app?
2. Can a Notification Service Extension write to the clipboard when a push arrives?

## Not explained

During one early run, each agent logged two incoming connections at startup that didn't speak the protocol. They were rejected, and didn't reproduce in 5 more agent runs or against a plain listener. The log now records the source address if they return.

## Joining from another network fails silently (fixed after 0.4.1)

Reported 2026-12-07. A Windows PC accepted an invite from a Mac, but each side only saw itself. The PC was on `192.168.1.x` behind a different router, while the group was on `192.168.50.x`. The only network they shared was Tailscale (`100.64.0.x`), and the PC was reachable from the Mac there on port 47820.

Two things meant the PC had nothing to dial:

- Invites only carried private and link-local IPv4 addresses. Tailscale's `100.64.0.0/10` addresses were dropped both when making the invite and when reading it.
- mDNS doesn't cross Tailscale or other routed networks, so discovery couldn't fill the gap.

Accepting the invite still succeeded, because the group key was valid, so nothing told the user it would never connect.

A second problem made invites worse over time: a device put the addresses it had been invited with (another device's addresses, which go stale under DHCP) ahead of its own, and invites hold at most 16. The Mac's invite led with `192.168.50.150`, which the Mac mini had since moved off.

Both are fixed: `100.64.0.0/10` is accepted, and a device lists its own current addresses first. Devices that joined with an old invite need a fresh one, or `"100.64.x.y:47820"` added to `pairing_addresses` in their `config.json`. The iPhone app still rejects `100.64.0.0/10` in `Address(inviteEndpoint:)` and `isLocalPeer`.

If a joined device sees no one, compare its IPv4 address (`ipconfig`, `ifconfig`) with the inviting device's. A different subnet means it can only connect through an address that's in the invite.
