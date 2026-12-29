// Optional Tdarr customFunction. Run only on a validated, same-path replacement.
// Linux, Python 3.8+ and a filesystem supporting renameat2(RENAME_EXCHANGE).
// This step publishes the upstream verified bytes. It never changes tracks.
const fs = require('fs');
const path = require('path');
const { execFile } = require('child_process');
const { promisify } = require('util');

function snapshot(file, expected) {
    const stat = fs.lstatSync(file, { bigint: true });
    const observed = fs.lstatSync(file);
    if (!stat.isFile() || stat.size <= 0n ||
        !['dev', 'ino', 'size'].every(key => Number.isSafeInteger(observed[key])
            && BigInt(observed[key]) === stat[key]) ||
        (expected && !['dev', 'ino', 'size', 'mtimeMs'].every(key => observed[key] === expected[key]))) {
        throw new Error('Expected a nonempty regular file matching the verified input');
    }
    return [stat.dev, stat.ino, stat.size, stat.mtimeNs, stat.ctimeNs].map(String);
}

module.exports = async (args) => {
    const state = JSON.parse(args.variables.user.combinedState);
    const source = args.originalLibraryFile._id;
    const candidate = args.inputFileObj._id;
    if (!state.stat || !args.inputFileObj.statSync || source !== state.source || source !== state.destination ||
        !path.isAbsolute(args.workDir) ||
        ![source, candidate].every(value => path.isAbsolute(value) && path.resolve(value) === value)) {
        throw new Error('Only validated same-path replacements can be published');
    }

    const directory = fs.realpathSync(path.dirname(source));
    const work = fs.realpathSync(args.workDir);
    if (work === path.sep || !fs.realpathSync(candidate).startsWith(work + path.sep) ||
        fs.realpathSync(source).startsWith(work + path.sep)) {
        throw new Error('Expected a distinct candidate under the job work directory');
    }
    const input = [source, candidate, directory, snapshot(source, state.stat),
        snapshot(candidate, args.inputFileObj.statSync)];
    args.jobLog('File has changed, replacing original file');
    try {
        await promisify(execFile)('python3', ['-I', '-c', publish, JSON.stringify(input)]);
    } catch (error) {
        throw new Error(error.stderr || 'Atomic publication failed. Check Python and filesystem support.');
    }
    return { outputFileObj: { _id: source }, outputNumber: 1, variables: args.variables };
};

// Keep the helper inline so the flow can be installed as one customFunction.
// File descriptors stay open until this short-lived child process exits.
const publish = `import ctypes, hashlib, json, os, secrets, stat, sys

source, candidate, directory, source_id, candidate_id = json.loads(sys.argv[1])
parent, name = os.path.split(source)
stage = ".tdarr-" + secrets.token_hex(16) + ".part"
dir_fd = os.open(directory, os.O_DIRECTORY | os.O_RDONLY | os.O_NOFOLLOW)
flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
old = os.open(name, flags, dir_fd=dir_fd)
new = os.open(candidate, flags)

def require(condition):
    if not condition:
        raise RuntimeError("The source, input or stage changed during publication")

def check(item, expected):
    require(stat.S_ISREG(item.st_mode) and item.st_size > 0)
    require([str(value) for value in (item.st_dev, item.st_ino, item.st_size,
            item.st_mtime_ns, item.st_ctime_ns)] == expected)

def entry(path):
    return os.stat(path, dir_fd=dir_fd, follow_symlinks=False)

def unchanged():
    require(os.path.samestat(os.stat(parent), os.fstat(dir_fd)))
    check(entry(name), source_id)
    check(os.lstat(candidate), candidate_id)

def fingerprint(item):
    # Exchanging names changes ctime on Linux.
    return (item.st_dev, item.st_ino, item.st_size, item.st_mtime_ns,
            item.st_mode, item.st_uid, item.st_gid)

rename = ctypes.CDLL(None, use_errno=True).renameat2
def exchange():
    if rename(dir_fd, os.fsencode(stage), dir_fd, os.fsencode(name), 2) != 0:
        code = ctypes.get_errno()
        raise OSError(code, os.strerror(code))

original = os.fstat(old)
check(original, source_id)
check(os.fstat(new), candidate_id)
require(not os.path.samestat(original, os.fstat(new)))
unchanged()
out = os.open(stage, os.O_RDWR | os.O_CREAT | os.O_EXCL, 0o600, dir_fd=dir_fd)
try:
    expected, actual = hashlib.sha256(), hashlib.sha256()
    block = 4 * 1024 * 1024
    with os.fdopen(out, "r+b", closefd=False) as copy:
        while chunk := os.read(new, block):
            expected.update(chunk)
            copy.write(chunk)
        copy.seek(0)
        while chunk := copy.read(block):
            actual.update(chunk)
    require(expected.digest() == actual.digest() and os.fstat(out).st_size == os.fstat(new).st_size)
    if (original.st_uid, original.st_gid) != (os.fstat(out).st_uid, os.fstat(out).st_gid):
        os.fchown(out, original.st_uid, original.st_gid)
    os.fchmod(out, original.st_mode & 0o777)
    os.fsync(out)
    staged = os.fstat(out)
    require(os.path.samestat(staged, entry(stage)))
    unchanged()
    exchange()
except BaseException:
    # Never unlink a displaced file, including on an interrupt after the exchange.
    if os.path.samestat(os.fstat(out), entry(stage)):
        os.unlink(stage, dir_fd=dir_fd)
    raise

# If another writer won the last instant, put its version back only while
# ours is still installed. Leave a disputed hidden file for recovery.
displaced = entry(stage)
require(fingerprint(entry(name)) == fingerprint(staged))
if fingerprint(displaced) != fingerprint(original):
    if os.path.samestat(entry(name), staged) and os.path.samestat(entry(stage), displaced):
        exchange()
        os.fsync(dir_fd)
    raise RuntimeError("Concurrent replacement, retained " + stage)
os.fsync(dir_fd)
require(os.path.samestat(os.stat(parent), os.fstat(dir_fd)))
require(fingerprint(entry(stage)) == fingerprint(original) and fingerprint(entry(name)) == fingerprint(staged))
os.unlink(stage, dir_fd=dir_fd)
os.fsync(dir_fd)`;
