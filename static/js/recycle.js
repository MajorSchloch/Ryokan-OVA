// Recycle Bin page (/library/recycle, issue #123).
//
// Three actions, all plain fetch POSTs against the JSON endpoints in
// handlers/library/recycle.rs. Rows are removed client-side on success
// and the summary line is recomputed from the surviving rows'
// `data-bytes`, so the page never needs a full reload (which would wipe
// the outcome toast). `var` at module scope: this file re-executes on
// every hx-boost body swap and `let`/`const` would throw a
// redeclaration SyntaxError.

var recycleInFlight = false;

function recycleHumanBytes(n) {
    var units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
    var v = Number(n) || 0;
    var i = 0;
    while (v >= 1024 && i < units.length - 1) {
        v /= 1024;
        i += 1;
    }
    return i === 0 ? Math.round(v) + ' B' : v.toFixed(1) + ' ' + units[i];
}

function recyclePost(url) {
    return fetch(url, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' }
    }).then(function (r) {
        return r.json().catch(function () {
            return { ok: false, message: 'HTTP ' + r.status };
        }).then(function (body) {
            return { status: r.status, body: body };
        });
    });
}

function recycleToast(kind, title, body) {
    if (!window.ryokanToast) return;
    window.ryokanToast({ kind: kind, title: title, body: body, log: kind === 'error' });
}

function recycleSetRowBusy(id, busy) {
    var row = document.getElementById('recycle-' + id);
    if (!row) return;
    row.classList.toggle('recycle-busy', busy);
    row.querySelectorAll('button').forEach(function (b) { b.disabled = busy; });
}

// Drop a row, collapse its date section when empty, and refresh the
// summary counts from whatever rows remain.
function recycleRemoveRow(id, restored) {
    var row = document.getElementById('recycle-' + id);
    if (row) {
        if (restored) {
            // A restore can change every matching episode in this release.
            document.querySelectorAll('#recycle-groups .recycle-entry').forEach(function (other) {
                if (other === row || other.dataset.category === 'folder') return;
                if (row.dataset.series && row.dataset.series !== other.dataset.series && row.dataset.category !== 'folder') return;
                var details = other.querySelector('details');
                delete details.dataset.loading;
                details.open = false;
                other.dataset.category = 'unknown';
                other.querySelector('.recycle-current').textContent = 'Library changed. Compare files to check again.';
            });
        }
        var section = row.closest('.recycle-group');
        row.remove();
        // Drop the date group once its last entry is gone.
        if (section && !section.querySelector('.recycle-entry')) section.remove();
    }
    recycleRefreshSummary();
}

function recycleFilter(button) {
    document.querySelectorAll('.recycle-choices button').forEach(function (b) {
        b.setAttribute('aria-pressed', String(b === button));
    });
    recycleRefreshSummary();
}

function recycleRefreshSummary() {
    var groups = document.getElementById('recycle-groups');
    if (!groups) return;
    var active = document.querySelector('.recycle-choices [aria-pressed="true"]');
    var filter = active ? active.dataset.filter : 'all';
    var count = 0, bytes = 0, totals = { all: 0 };
    groups.querySelectorAll('.recycle-entry').forEach(function (row) {
        var key = row.dataset.category;
        totals.all++;
        totals[key] = (totals[key] || 0) + 1;
        row.hidden = filter !== 'all' && filter !== key;
        if (row.hidden) return;
        bytes += Number(row.dataset.bytes) || 0;
        count++;
    });
    groups.querySelectorAll('.recycle-group').forEach(function (section) {
        section.hidden = !section.querySelector('.recycle-entry:not([hidden])');
    });
    document.querySelectorAll('.recycle-choices button').forEach(function (b) {
        b.querySelector('span').textContent = String(totals[b.dataset.filter] || 0);
    });
    document.getElementById('recycle-total-entries').textContent = String(count);
    document.getElementById('recycle-unit').textContent = count === 1 ? 'item' : 'items';
    document.getElementById('recycle-total-size').textContent = recycleHumanBytes(bytes);
    var emptyBtn = document.getElementById('recycle-empty-btn');
    if (emptyBtn) {
        emptyBtn.disabled = totals.all === 0;
        emptyBtn.hidden = filter !== 'all';
    }
    var empty = document.getElementById('recycle-empty-state');
    if (empty) {
        empty.hidden = count !== 0;
        empty.textContent = filter !== 'all' || groups.dataset.filtered === 'true'
            ? 'Nothing matches these filters.' : 'The recycle bin is empty.';
    }
}

async function recycleRestore(id) {
    var row = document.getElementById('recycle-' + id);
    if (!row || recycleInFlight || !window.ryokanConfirm) return;
    var folder = row.dataset.category === 'folder';
    var result = await window.ryokanConfirm({
        title: folder ? 'Restore the entire folder?' : 'Restore this copy?',
        body: row.querySelector('h4').textContent + ' · ' + (folder
            ? 'The whole folder returns to its original location. This does not add the release back to Ryokan.'
            : 'This puts the recycled file and its companions back at the original location. It will not overwrite an existing file. If the current episode has a different filename, you could end up with two copies.'),
        yesLabel: folder ? 'Restore folder' : 'Restore copy',
        noLabel: 'Cancel'
    });
    if (!row.isConnected || !result || !result.ok) return;

    if (recycleInFlight) return;
    recycleInFlight = true;
    recycleSetRowBusy(id, true);
    recyclePost('/api/library/recycle/' + encodeURIComponent(id) + '/restore')
        .then(function (res) {
            if (res.body && res.body.ok) {
                recycleToast('success', 'Restored', res.body.message || 'Restored');
                recycleRemoveRow(id, true);
            } else {
                recycleToast('error', 'Restore failed', (res.body && res.body.message) || ('HTTP ' + res.status));
                recycleSetRowBusy(id, false);
            }
        })
        .catch(function (e) {
            recycleToast('error', 'Restore failed', (e && e.message) || 'Network error');
            recycleSetRowBusy(id, false);
        })
        .then(function () { recycleInFlight = false; });
}

function recycleDeleteNow(id) {
    if (recycleInFlight || !window.ryokanConfirm) return;
    var row = document.getElementById('recycle-' + id);
    if (!row) return;
    var label = row.querySelector('h4').textContent + ' · ' + row.dataset.bytesLabel;
    var scope = row.dataset.category === 'folder' ? 'the entire recycled folder' : 'the recycled copy and its companion files';
    window.ryokanConfirm({
        title: 'Delete permanently?',
        body: label + ' · This permanently deletes ' + scope + '. Your library is unchanged. This may be your last copy and cannot be undone.',
        yesLabel: 'Delete permanently',
        noLabel: 'Cancel',
        danger: true
    }).then(function (result) {
        if (!result || !result.ok || !row.isConnected || recycleInFlight) return;
        recycleInFlight = true;
        recycleSetRowBusy(id, true);
        return recyclePost('/api/library/recycle/' + encodeURIComponent(id) + '/purge')
            .then(function (res) {
                if (res.body && res.body.ok) {
                    recycleToast('success', 'Deleted', res.body.message || 'Deleted permanently');
                    recycleRemoveRow(id);
                } else {
                    recycleToast('error', 'Delete failed', (res.body && res.body.message) || ('HTTP ' + res.status));
                    recycleSetRowBusy(id, false);
                }
            })
            .catch(function (e) {
                recycleToast('error', 'Delete failed', (e && e.message) || 'Network error');
                recycleSetRowBusy(id, false);
            })
            .then(function () { recycleInFlight = false; });
    });
}

function recycleEmpty(btn) {
    if (btn.hidden || btn.disabled || recycleInFlight || !window.ryokanConfirm) return;
    var countEl = document.getElementById('recycle-total-entries');
    var sizeEl = document.getElementById('recycle-total-size');
    var count = countEl ? countEl.textContent : '';
    var size = sizeEl ? sizeEl.textContent : '';
    window.ryokanConfirm({
        title: 'Empty recycle bin?',
        body: 'Permanently delete all recovery copies, including entire folders and any without a verified replacement (' + count + ' item' + (count === '1' ? '' : 's') + ', ' + size + '). This cannot be undone.',
        yesLabel: 'Empty recycle bin',
        noLabel: 'Cancel',
        danger: true
    }).then(function (result) {
        if (!result || !result.ok || !btn.isConnected || btn.hidden || recycleInFlight) return;
        recycleInFlight = true;
        if (btn) { btn.disabled = true; btn.textContent = 'Emptying...'; }
        return recyclePost('/api/library/recycle/empty')
            .then(function (res) {
                if (res.body && res.body.ok) {
                    recycleToast('success', 'Recycle bin emptied', res.body.message || '');
                    document.querySelectorAll('#recycle-groups .recycle-group').forEach(function (s) { s.remove(); });
                    recycleRefreshSummary();
                } else {
                    recycleToast('error', 'Empty failed', (res.body && res.body.message) || ('HTTP ' + res.status));
                }
            })
            .catch(function (e) {
                recycleToast('error', 'Empty failed', (e && e.message) || 'Network error');
            })
            .then(function () {
                recycleInFlight = false;
                if (btn) { btn.textContent = 'Empty recycle bin'; btn.disabled = false; recycleRefreshSummary(); }
            });
    });
}

// Opening an entry inspects only that pair. Closing and reopening refreshes the comparison.
async function recycleCompare(details) {
    if (!details.open || details.dataset.loading) return;
    var target = details.querySelector('.recycle-comparison');
    var row = details.closest('.recycle-entry');
    var token = String(performance.now());
    details.dataset.loading = token;
    target.textContent = 'Inspecting files…';
    try {
        var response = await fetch(details.dataset.url, { redirect: 'error' });
        if (!response.ok) throw new Error();
        var html = await response.text();
        if (details.dataset.loading !== token || !row.isConnected) return;
        target.innerHTML = html;
        var check = target.querySelector('[data-check]');
        if (check) {
            row.querySelector('.recycle-current').replaceChildren(...check.childNodes);
            row.dataset.category = check.dataset.check;
            check.remove();
        }
    } catch (_) {
        if (details.dataset.loading !== token || !row.isConnected) return;
        target.textContent = 'Could not load the comparison. Close and reopen to retry.';
        if (row.dataset.category !== 'folder') {
            row.dataset.category = 'unknown';
            row.querySelector('.recycle-current').textContent = 'Library copy unverified. Please retry.';
        }
    } finally {
        if (details.dataset.loading === token && row.isConnected) {
            delete details.dataset.loading;
            var filter = document.querySelector('.recycle-choices [aria-pressed="true"]');
            if (!row.hidden && details.open && filter && filter.dataset.filter !== 'all' && filter.dataset.filter !== row.dataset.category) {
                // Keep the inspected result visible when fresh facts change its category.
                var top = row.getBoundingClientRect().top;
                recycleFilter(document.querySelector('.recycle-choices [data-filter="all"]'));
                window.scrollBy(0, row.getBoundingClientRect().top - top);
                recycleToast('info', 'Showing all items', 'The updated result moved to a different group.');
            } else {
                recycleRefreshSummary();
            }
        }
    }
}
