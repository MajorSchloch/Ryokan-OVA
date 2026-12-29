# Same-path publication from Tdarr

This optional final step runs inside a Linux Tdarr worker. Companion does
not install it. Use it only after the flow has verified the finished video,
audio and subtitle tracks and passed a decode check.

The worker needs Node.js, Python 3.8 or later, and Linux libc and filesystem
support for `renameat2(RENAME_EXCHANGE)`. Allow room for one complete copy
beside the original file. The worker must be able to preserve its owner,
group and ordinary permission bits.

## Flow contract

1. Save a copy of the current flow. Test a cloned flow on disposable media.
2. Before processing, capture `source`, `destination` and the original Node
   `fs.statSync` values `dev`, `ino`, `size` and `mtimeMs` in
   `args.variables.user.combinedState` as a JSON string containing
   `{ source, destination, stat }`. Both paths must equal
   `args.originalLibraryFile._id`. Route extension changes and renames separately.
3. After validation, replace the final replacement step with one
   `customFunction` containing [atomic-publish.js](atomic-publish.js).
   Keep the existing step ID. The candidate must be a regular file under
   `args.workDir`. The function requires `args.inputFileObj.statSync`
   from the verified candidate. Upstream validation must cover that exact file.
4. Use output 1 as the final library path. A failure must stop the flow.
   Never fall through to a second replacement step.

The worker copies the candidate to a hidden `.part` file, checks its
contents, flushes it, rechecks both identities and exchanges the two library
directory entries in one operation. An existing reader can finish reading
the original inode. Opening the path again reads the new encode, so a client
that reopens by byte offset may need to seek again. Other hardlinks retain
the original bytes.

A concurrent update or interruption can leave a hidden `.tdarr-*.part`
file for recovery. Check both versions before removing anything. The
worker keeps the candidate in the job cache for normal Tdarr cleanup.

Run `node --test tdarr/atomic-publish.test.js` from the Companion directory
on Linux with separate temporary storage and `/dev/shm` filesystems.
