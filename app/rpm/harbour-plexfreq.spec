Name: harbour-plexfreq
Version: 0.2.3
Release: 1
Summary: Plex music player for Sailfish OS
License: GPLv3+
Source0: %{name}-%{version}.tar.bz2
BuildRequires: pkgconfig(sailfishapp) >= 1.0.2
BuildRequires: pkgconfig(Qt5Core)
BuildRequires: pkgconfig(Qt5Qml)
BuildRequires: pkgconfig(Qt5Quick)
BuildRequires: pkgconfig(libpulse)
Requires: sailfishsilica-qt5 >= 0.10.9

%description
Native QML music player with a Rust Plex backend, browser authentication,
music libraries, search, playlists and direct-stream audio playback.

%prep
%setup -q -n %{name}-%{version}

%build
%qmake5
make %{?_smp_mflags}
strip --strip-unneeded harbour-plexfreq

%install
%qmake5_install

%files
%defattr(-,root,root,-)
%{_bindir}/%{name}
%{_datadir}/%{name}
%{_datadir}/applications/%{name}.desktop
%{_datadir}/icons/hicolor/*/apps/%{name}.png

%changelog
* Fri Dec 18 2026 PlexFreq contributors - 0.2.3-1
- Pausing (including the automatic pause when a Bluetooth device disconnects) or reaching the end of the queue no longer keeps the phone awake with an active audio stream
- Radio downloads now work with Jellyfin servers
- Messages and settings no longer name Plex when another server is in use
* Mon Dec 14 2026 PlexFreq contributors - 0.2.2-1
- Malformed server responses and media files (huge byte ranges, MP4 box sizes or edit lists) no longer crash playback or make a track play as empty
- Seeking and track lengths reported to media controls no longer overflow on extreme values
- A corrupt saved radio state no longer crashes the app
* Mon Nov 30 2026 PlexFreq contributors - 0.2.1-1
- MP3s with certain tags (UTF-16 text, or tags over 1 MB) no longer fail with "unsupported audio codec"
- Updated dependencies
* Mon Nov 23 2026 PlexFreq contributors - 0.2.0-1
- Jellyfin servers (10.9 or newer) are supported next to Plex: sign in with a password or Quick Connect
- Browsing, search, home sections, genre and year filters, playback, transcoding, downloads, lyrics, favourites, playlists, play history and radio work on Jellyfin
- Features a Jellyfin server does not offer, such as sonic radio, stations and smart playlists, are hidden
* Wed Nov 11 2026 PlexFreq contributors - 0.1.11-1
- No more freezes when browsing a large library, opening artists or switching to Discover
- The log records why queued tracks are not cached ahead (cache full, track too large, downloads off)
- Improved translations in 35 languages
* Sat Nov 07 2026 PlexFreq contributors - 0.1.10-1
- Recently added and other home sections open again
- A saved library no longer leaves the app stuck offline; search uses downloaded music while the server is unreachable
- Titles and names with Latin-1 characters display correctly
- Playback pauses with a notification when the audio output stops accepting sound
- Proper translations in all 39 languages
* Fri Oct 23 2026 PlexFreq contributors - 0.1.9-1
- Retain application errors and radio refresh warnings in silent system notifications
* Thu Oct 22 2026 PlexFreq contributors - 0.1.8-1
- Next during a radio no longer waits for the server when the next track is downloaded
- Send less metadata over Bluetooth, keeping the car's position in sync
- Resume transcodes the server cuts short; play received audio before reporting a broken transfer
- Show held downloads, failed offline saves and tracks no longer on the server
- Artwork no longer carries the Plex token in image addresses; offline library browsing is paged
* Mon Oct 19 2026 PlexFreq contributors - 0.1.7-1
- Buffer before resuming a stalled stream; defer the next track's download while the current one catches up
- Downloads yield to a starving stream; recover dropped streams in the engine (transcode restart)
- Mobile quality only on cellular, 320 kbps default for new installs; radio keeps playing cached tracks
* Fri Oct 16 2026 PlexFreq contributors - 0.1.6-1
- Fix stutter and stuck playback: use PulseAudio flow control, own 300 ms buffer
* Fri Oct 16 2026 PlexFreq contributors - 0.1.5-1
- Pure-Rust audio engine (Symphonia decoding, PulseAudio output); Harbour validation passes
- Fix Bluetooth disconnect auto-pause stalling after signal bursts
* Thu Oct 15 2026 PlexFreq contributors - 0.1.4-1
- Production review fixes across playback, cache, offline, runtime and UI
- Split session storage; shared async I/O runtime; event-driven MPRIS
- Harbour launcher icon sizes
* Thu Oct 15 2026 PlexFreq contributors - 0.1.3-3
- Preserve output position across sink clock resets and diagnose raw clock queries
* Tue Oct 13 2026 PlexFreq contributors - 0.1.3-2
- Preserve resume position across idle restart and show saved playback progress
* Tue Oct 13 2026 PlexFreq contributors - 0.1.3-1
- Playback recovery and reliability fixes
* Mon Oct 12 2026 PlexFreq contributors - 0.1.2-1
- Rolling queues
* Mon Oct 12 2026 PlexFreq contributors - 0.1.1-1
- Reliability improvements
* Fri Oct 02 2026 PlexFreq contributors - 0.1.0-1
- Initial Rust backend and native Sailfish/desktop music player
