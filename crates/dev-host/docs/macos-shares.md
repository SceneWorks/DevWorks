# macOS: authenticated NAS shares and `dev-host check` recovery

The Macs (runners `nax-macos` and `nax-macos-2`) keep the dev-host root on the NAS share
mounted at `/Volumes/Work` (`DEV_HOST_ROOT=/Volumes/Work/dev-host`) and the Hugging Face hub
on the share at `/Volumes/Models` (a `required_mount` in the root's `dev-host.conf`). This page
covers three things: setting up each Mac's own authenticated account (requirement E15: no
guest access), what `dev-host check` does when a share hangs or drops, and how to verify that
recovery before relying on it.

## 1. One authenticated account per Mac (E15)

A share that holds anything a job runs, builds or loads must only be writable by
authenticated accounts of the in-scope hosts. `dev-host check` never remounts a share as guest,
and it refuses a mount table entry that shows `//GUEST:@…` as the source to remount from. A Mac
that still mounts its shares as guest therefore gets no automatic recovery.

On the NAS (Tower), Michael does this once:

- Create one user per Mac (for example one for `nax-macos`, one for `nax-macos-2`), each with
  read/write access to `Work` and `Models`.
- Set both shares so that guests have no write access. On Unraid that is the share's SMB
  security setting **Private**, with read/write for those users only.
- Check it from any machine: a guest mount of either share must fail to create a file.

On **each** Mac, logged in to the desktop as the runner's user, and with the runner idle:

1. Unmount the guest mounts: `diskutil unmount /Volumes/Work` and
   `diskutil unmount /Volumes/Models`.
2. In Finder, choose **Go → Connect to Server**, enter `smb://<account>@<tower>/Work`, then
   choose **Registered User** and enter that Mac's NAS password. Tick **Remember this password
   in my keychain**. Do the same for `smb://<account>@<tower>/Models`.
3. Check what is mounted: `mount | grep smbfs`. Both lines must start with
   `//<account>@`, not `//GUEST:@`, and end with `mounted by <runner user>`.
4. Check that the keychain holds the password, without printing it:
   `security find-internet-password -s <tower> -a <account> >/dev/null && echo stored`. Use
   the server name exactly as it appears in the `mount` line.
5. So the shares come back after a reboot, add `/Volumes/Work` and `/Volumes/Models` under
   **System Settings → General → Login Items**. Remove any old login item that mounted them as
   guest.
6. Write `~/.local/share/dev-host/remount.conf` with the sources `dev-host check` remounts
   from. It never holds a password:

   ```
   /Volumes/Work = smb://<account>@<tower>/Work
   /Volumes/Models = smb://<account>@<tower>/Models
   ```

   Without this file, a share that is still in the mount table can be remounted from its
   entry there. A share that has dropped out of the table entirely cannot be, and the check
   names the line to add.

The runner must run in that user's logged-in desktop session, which is what the `svc.sh`
LaunchAgent does; a LaunchDaemon won't work. A remount has to reach the login keychain and
NetFS, and macOS SMB mounts serve the account that mounted them. Every recovery logs the
user and the launchd session (`launchctl managername`; `Aqua` is the desktop session).

## 2. What `dev-host check` does when a share hangs or drops

The runner's job-started hook (`ACTIONS_RUNNER_HOOK_JOB_STARTED`, the script
`~/.local/share/dev-host/job-started.sh`) only runs `dev-host check`. It needs no change.

1. **Read the host name.** `scutil --get LocalHostName` gets 2 s, on its own. A slow `scutil`
   fails as itself and is never reported as a hung volume.
2. **Run the fast check.** It gets 8 s, unchanged. A missing `hosts/<host>/` is reported at
   once, together with the key dev-host looked for (the LocalHostName) and what `hosts/`
   holds, and it points out an entry that looks like this Mac under an earlier name (`-2`). If it times out, the message names the step
   and the path that did not answer, and how long it waited, for example:
   `/Volumes/Work/dev-host/.dev-host-root did not respond within 8s (reading the marker took
   8.0s without an answer, 0.1s into the check)`.
3. **Recover, on macOS only.** This runs when the failure is a hung or missing volume under
   `/Volumes`. It is one recovery, serialized per Mac by
   `~/.local/share/dev-host/remount.lock`, and bounded by **60 s**:
   - Log what the mount table shows: the entry, the account that mounted it, and the user and
     session the check runs as.
   - If the volume is still listed, try the path that timed out a second time, with up to 25 s
     to answer. That second try asks the NAS for a name it has never seen, so a cached answer
     can't pass for a live share. If it answers, the time it took is logged (an idle NAS
     waking its disks), nothing is unmounted, and the check runs again.
   - If it still doesn't answer, force-unmount it (`diskutil unmount force`, then
     `umount -f`), but **only if no other process has a file open on it** (`lsof`). A share
     in use, or one whose users can't be established, is never unmounted; the check fails and
     names the processes.
   - Mount the share again with this Mac's account and its keychain password, from
     `remount.conf` or else the mount table entry, through a Finder-style NetFS mount
     (`osascript … mount volume`): the path that reads Finder's saved keychain password
     (`mount_smbfs -N` reads only `nsmb.conf`). NetFS names the mount point after the share,
     so the share's name must match the folder (`Work` for `/Volumes/Work`), and a leftover
     empty `/Volumes/Work` folder is removed first so the mount does not land at `Work-1`.
   - The new mount must be an authenticated SMB mount at the same mount point. A guest result
     is unmounted again; 10 s of the budget is always kept back for that.
   - Wait for the root's `.dev-host-root` marker, then run the full check again. Only its pass
     counts: marker, device differs from `/`, `hosts/<host>/`, every `required_mount`.
4. **Log every step.** Each step goes to stderr and, in GitHub Actions, to a
   `::notice title=dev-host remount::` line in the job log. A failed recovery prints the
   check's own message, then what the mount table and context showed, then the remount error.

**Deadline.** A failure that no remount can fix still fails within 10 s, as before: unset
variable, missing marker on a mounted volume, missing host folder, or Windows. A hung or
missing share can now take up to about 70 s before `dev-host check` passes or fails: 2 s for
the host name, 8 s for the fast check and 60 s for the recovery. The DW-1 acceptance limit of
"fails within 10 s" applies only to the first group. `env`, `lock-dir`, `init-host` and the
cargo shim never remount, and keep the 10 s limit.

## 3. Verify recovery through the real hook before relying on it

Do this on each Mac after installing the new binary (`dev-host install --version <X>`):

1. Make sure the Mac is idle: no job is running, and no agent session or Terminal is using
   `/Volumes/Models`.
2. Run `diskutil unmount /Volumes/Models`.
3. Start one cheap job on that runner, for example by re-running a short job that targets
   it.
4. Open the job's **Set up job** log and look for these lines:
   `dev-host: /Volumes/Models is not mounted; …`,
   `mounting smb://<account>@<tower>/Models at /Volumes/Models with this host's account`,
   `/Volumes/Models is back and the check passes`. The job must then run normally.
5. Watch the Mac's screen while it runs. Recovery must not show any dialog. If a keychain
   prompt appears (for example "osascript wants to use … in your keychain"), click
   **Always Allow** and repeat from step 2 until a run passes with nothing on screen. A
   prompt that nobody answers holds the hook until the 60 s budget ends.

The hung-share path (force-unmount) can't be drilled safely on a share in use. It is covered
by the unit tests, and the next real hang will log every step it took.

## If it still fails

Run these on the Mac, as the runner's user, and attach their output to the issue together with
the job's `dev-host` log lines:

```sh
mount | grep -i smbfs
ls -la /Volumes
ls -la /Volumes/Work/dev-host/hosts/
scutil --get LocalHostName   # the key dev-host uses for hosts/<host>
scutil --get HostName; scutil --get ComputerName; hostname
time stat /Volumes/Work/dev-host/.dev-host-root
time stat /Volumes/Work/dev-host/hosts/"$(scutil --get LocalHostName)"
time cat /Volumes/Work/dev-host/dev-host.conf >/dev/null
cat ~/.local/share/dev-host/remount.conf
ls ~/Library/LaunchAgents | grep -i actions.runner
launchctl print gui/$(id -u) | grep -i actions.runner
launchctl managername
```

Run the three `time` lines twice: a first run that takes seconds and a second that is
instant means the NAS was waking a disk. Then run `launchctl print gui/$(id -u)/<label from
the line above>`. Its `username`, `state`
and `domain` show which account and session the runner runs in.
