// Run on Linux with node --test tdarr/atomic-publish.test.js
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const publish = require('./atomic-publish.js');

function fixture(t) {
    function temp(parent) {
        const dir = fs.mkdtempSync(path.join(parent, 'atomic-test-'));
        t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
        return dir;
    }
    const root = temp(os.tmpdir());
    const work = temp('/dev/shm');
    const alias = path.join(root, 'release');
    fs.symlinkSync('library', alias);
    fs.mkdirSync(path.join(root, 'library'));
    const source = path.join(alias, "Episode 1 '開' [v1].mkv");
    const candidate = path.join(work, 'validated.mkv');
    fs.writeFileSync(source, 'Original', { mode: 0o640 });
    fs.writeFileSync(candidate, Buffer.alloc(1024 * 1024, 42));
    const stat = fs.statSync(source);
    const state = { source, destination: source, stat };
    const events = [];
    const args = {
        workDir: work + '/',
        originalLibraryFile: { _id: source },
        inputFileObj: { _id: candidate, statSync: fs.statSync(candidate) },
        variables: { user: { combinedState: JSON.stringify(state) } },
        jobLog: message => events.push(message)
    };
    return { args, root, alias, source, candidate, events };
}

test('cross-device copy keeps the path, open readers, permissions and original hardlinks intact', async t => {
    const { args, root, alias, source, candidate, events } = fixture(t);
    const seed = path.join(root, 'seed.mkv');
    fs.linkSync(source, seed);
    const existing = fs.openSync(source, 'r');
    t.after(() => fs.closeSync(existing));
    const before = fs.readFileSync(source);
    const after = fs.readFileSync(candidate);
    assert.notEqual(fs.statSync(source).dev, fs.statSync(candidate).dev);
    let writing = true;
    async function readWhilePublishing() {
        do {
            const read = await fs.promises.readFile(source);
            assert.ok(read.equals(before) || read.equals(after));
        } while (writing);
    }
    const [result] = await Promise.all([
        publish(args).finally(() => { writing = false; }),
        readWhilePublishing()
    ]);
    assert.deepEqual(result, { outputFileObj: { _id: source }, outputNumber: 1, variables: args.variables });
    assert.ok(events.includes('File has changed, replacing original file'));
    assert.deepEqual(fs.readFileSync(existing), before);
    assert.deepEqual(fs.readFileSync(seed), before);
    assert.deepEqual(fs.readFileSync(source), after);
    assert.deepEqual(fs.readFileSync(candidate), after);
    assert.equal(fs.statSync(source).mode, fs.statSync(seed).mode);
    assert.deepEqual(fs.readdirSync(alias), [path.basename(source)]);
});

test('hold a different destination, stale snapshots, symlink or foreign cache', async t => {
    const { args, alias, source, candidate } = fixture(t);
    await assert.rejects(publish({ ...args, inputFileObj: { _id: candidate } }), /same-path/);
    const old = args.variables.user.combinedState;
    args.variables.user.combinedState = JSON.stringify({ ...JSON.parse(old), destination: source + '.other' });
    await assert.rejects(publish(args), /same-path/);
    args.variables.user.combinedState = old;
    await assert.rejects(publish({ ...args, workDir: alias }), /distinct/);
    fs.renameSync(candidate, candidate + '.saved');
    fs.symlinkSync(candidate + '.saved', candidate);
    await assert.rejects(publish(args), /regular/);
    fs.unlinkSync(candidate);
    fs.writeFileSync(candidate, 'changed');
    await assert.rejects(publish(args), /regular/);
    fs.renameSync(source, source + '.saved');
    fs.writeFileSync(source, 'Replaced');
    args.inputFileObj.statSync = fs.statSync(candidate);
    await assert.rejects(publish(args), /regular/);
    assert.equal(fs.readFileSync(source, 'utf8'), 'Replaced');
    assert.equal(fs.readFileSync(source + '.saved', 'utf8'), 'Original');
});

// Inject a concurrent writer or I/O error at a precise point in the helper.
// The tested exchange and rollback both use the real Linux filesystem.
function inject(marker, instruction) {
    const code = fs.readFileSync(require.resolve('./atomic-publish.js'), 'utf8');
    assert.ok(code.includes(marker));
    const scope = {};
    new Function('module', 'require', code.replace(marker, instruction + '\n' + marker))(scope, require);
    return scope.exports;
}

test('a failed copy or changed worker file leaves the original in place', async t => {
    const { args, alias, source } = fixture(t);
    await assert.rejects(inject('    os.fsync(out)', '    raise OSError("disk full")')(args), /disk full/);
    await assert.rejects(inject('    os.fsync(out)', '    os.truncate(candidate, 8)')(args), /changed/);
    assert.equal(fs.readFileSync(source, 'utf8'), 'Original');
    assert.deepEqual(fs.readdirSync(alias), [path.basename(source)]);
});

test('a competing update in the last instant is restored and the disputed stage retained', async t => {
    const { args, alias, source, candidate } = fixture(t);
    fs.writeFileSync(source + '.other', 'Winner');
    const raced = inject('    exchange()\nexcept', '    os.replace(source + ".other", source)');
    await assert.rejects(raced(args), /Concurrent replacement/);
    assert.equal(fs.readFileSync(source, 'utf8'), 'Winner');
    const files = fs.readdirSync(alias).filter(file => file.endsWith('.part'));
    assert.equal(files.length, 1);
    assert.deepEqual(fs.readFileSync(path.join(alias, files[0])), fs.readFileSync(candidate));
});
