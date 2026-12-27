// Shared navigation and display state. This module never starts acquisition.
(() => {
    window.__ryokanLibraryManagementCleanup?.();
    const libraryPath = /^\/(?:library\/(?:table|activity))?$/;
    const originPath = /^\/(?:calendar|wanted)$/;
    const franchisePath = /^\/franchises\/[^/]+$/;
    const releasePath = /^\/(?:series\/\d+|anime\/(?:anilist|mal)\/\d+)$/;
    function localUrl(value) {
        if (!value || !/^\/(?!\/)/.test(value)) return null;
        try {
            const url = new URL(value, location.origin);
            if (url.origin === location.origin && !url.pathname.startsWith('//')) return url;
        } catch { /* Invalid navigation parameters are ignored. */ }
        return null;
    }
    const path = url => url.pathname + url.search;
    const pageSelector = '[data-title-page], #library-grid, #library-table, #wanted-list, #calendar-list';
    // Store view state only. The server still supplies fresh rows on every return.
    function rememberPosition(key, state) {
        const positions = read('ryokan.libraryScroll', {});
        delete positions[key];
        if (state) positions[key] = state;
        write('ryokan.libraryScroll', Object.fromEntries(Object.entries(positions).slice(-80)));
    }
    function sourcePath() {
        const url = new URL(location.href);
        // Keep relative calendar views (including Today) on the displayed day.
        const period = document.querySelector('#calendar-list .calendar-period');
        if (period) {
            url.searchParams.set('date', period.dataset.date);
            url.searchParams.set('range', period.dataset.range);
        }
        return path(url);
    }
    function read(key, fallback) { try { return JSON.parse(sessionStorage.getItem(key)) || fallback; } catch { return fallback; } }
    function write(key, value) { try { sessionStorage.setItem(key, JSON.stringify(value)); } catch { /* storage optional */ } }
    let cleanup = () => {}, mountedRoot = null;
    const lifecycle = {
        check: () => !!document.querySelector(pageSelector),
        mount() {
            const root = document.querySelector(pageSelector);
            if (!root || mountedRoot === root) return;
            cleanup();
            mountedRoot = root;
            const titlePage = document.querySelector('[data-title-page]');
            const params = new URLSearchParams(location.search);
            const origin = localUrl(params.get('return_to'));
            const fromQueue = origin && originPath.test(origin.pathname);
            const savedLibrary = localUrl(read('ryokan.libraryContext', {}).url);
            const library = [origin, savedLibrary].find(url => url && libraryPath.test(url.pathname));
            const libraryUrl = library ? path(library) : '/?individual=0';
            const returnUrl = fromQueue ? path(origin) : libraryUrl;
            const parent = localUrl(params.get('franchise_return'));
            document.querySelectorAll('[data-library-back]').forEach(a => { a.href = libraryUrl; });
            const back = titlePage?.querySelector('[data-context-back]');
            if (back) {
                back.href = returnUrl;
                if (fromQueue) {
                    back.hidden = false;
                    back.textContent = origin.pathname === '/wanted' ? '← Back to Wanted' : '← Back to Calendar';
                }
            }
            document.querySelectorAll('[data-franchise-back]').forEach(a => {
                if (parent && parent.pathname === a.pathname) {
                    a.href = path(parent);
                } else {
                    const url = new URL(a.href);
                    url.searchParams.set('return_to', returnUrl);
                    a.href = path(url);
                }
            });
            let timer = null, controller = null;
            const groups = [...document.querySelectorAll('details[data-franchise-section]')];
            const groupKey = group => group.querySelector('[data-franchise-release]')?.id;
            const saveScroll = () => {
                rememberPosition(sourcePath(), {
                    y: scrollY,
                    options: !!document.querySelector('[data-filter-options][open]'),
                    groups: Object.fromEntries(groups.map(group => [groupKey(group), group.open])),
                });
            };
            const click = event => {
                const a = event.target.closest('a[href]');
                if (!a || a.origin !== location.origin || a.matches('[data-franchise-reset]')) return;
                const destination = new URL(a.href);
                const toRelease = releasePath.test(destination.pathname);
                const toFranchise = franchisePath.test(destination.pathname);
                if (!titlePage && (toRelease || toFranchise)) {
                    // A fast click can beat the Library search debounce.
                    const search = document.getElementById('library-search');
                    if (search && search.value.trim() !== (new URL(location.href).searchParams.get('search') || '')) {
                        window.filterLibraryStatus?.();
                    }
                }
                saveScroll();
                if (a.matches('[data-franchise-review], [data-library-return]')) {
                    destination.searchParams.set('return_to', sourcePath());
                } else if ((toRelease || toFranchise) && !a.matches('[data-title-tab], [data-franchise-back], [data-graph-pick], [data-graph-timeline-link]')) {
                    const source = sourcePath();
                    if (libraryPath.test(location.pathname)) write('ryokan.libraryContext', {url: source});
                    destination.searchParams.set('return_to', titlePage ? returnUrl : source);
                    if (toRelease && franchisePath.test(location.pathname)) {
                        destination.searchParams.set('franchise_return', source);
                    }
                    // A fresh poster or status click should not restore old collapsed groups.
                    if (!titlePage) rememberPosition(path(destination), null);
                } else return;
                a.href = path(destination) + destination.hash;
            };
            document.addEventListener('click', click, true);
            window.addEventListener('pagehide', saveScroll);
            const downloadBox = titlePage?.querySelector('[data-scoped-downloads]');
            const tabs = titlePage ? [...titlePage.querySelectorAll('[data-title-tab]')] : [];
            const active = tabs.some(a => a.dataset.titleTab === params.get('tab')) ? params.get('tab') : titlePage?.dataset.defaultTab;
            if (titlePage) {
                titlePage.querySelectorAll('[data-title-panel]').forEach(p => { p.hidden = p.dataset.titlePanel !== active; });
                tabs.forEach(a => {
                    const u = new URL(location.href); u.searchParams.set('tab', a.dataset.titleTab);
                    a.href = u.pathname + u.search;
                    if (a.dataset.titleTab === active) a.setAttribute('aria-current', 'page');
                });
            }
            async function refreshDownloads() {
                if (!downloadBox?.isConnected || active !== 'downloads') return;
                if (controller) return;
                const requestController = new AbortController(); controller = requestController;
                try {
                    const response = await fetch(downloadBox.dataset.scopedDownloads, {signal: requestController.signal});
                    if (!response.ok) throw new Error('queue');
                    const html = await response.text();
                    if (downloadBox.isConnected && controller === requestController && !requestController.signal.aborted) downloadBox.innerHTML = html;
                } catch (e) {
                    if (e.name !== 'AbortError' && downloadBox.isConnected) downloadBox.textContent = 'Download status is unavailable. Try again or open Downloads.';
                } finally { if (controller === requestController) controller = null; }
            }
            if (active === 'downloads') { refreshDownloads(); timer = setInterval(refreshDownloads, 15000); }
            const filters = titlePage?.querySelector('[data-franchise-filters]');
            const filterNames = ['f_q', 'f_monitor', 'f_type', 'f_status', 'f_hide_unfollowed'];
            const rows = [...(titlePage?.querySelectorAll('[data-franchise-list] > [data-franchise-release]') ?? [])];
            const sections = [...(titlePage?.querySelectorAll('[data-franchise-section]') ?? [])];
            const releaseOrder = filters?.elements.f_order.value;
            function filterReleases(update) {
                const values = Object.fromEntries(new FormData(filters));
                values.f_q = values.f_q.trim();
                const url = new URL(location.href);
                if (update) {
                    filterNames.forEach(name => { values[name] ? url.searchParams.set(name, values[name]) : url.searchParams.delete(name); });
                    if (values.f_order) url.searchParams.set('f_order', values.f_order);
                    else url.searchParams.delete('f_order');
                    // Order changes can regroup the rows. Let the server render
                    // the chosen order while carrying the current filters along.
                    if (values.f_order !== releaseOrder) {
                        const keyboard = filters.querySelector('input[name=f_order]:focus-visible');
                        rememberPosition(path(url), {ordering: true, options: !!keyboard});
                        // Use the same boosted navigation as a normal tab click.
                        const releases = tabs.find(a => a.dataset.titleTab === 'releases');
                        releases.href = path(url);
                        releases.click();
                        return;
                    }
                }
                const applied = filterNames.filter(name => values[name]);
                const chips = filters.querySelector('[data-active-filters]');
                chips.replaceChildren();
                for (const name of applied) {
                    const label = name === 'f_q' ? '“' + values[name] + '”'
                        : filters.querySelector('input[name="' + name + '"]:checked').labels[0].textContent.trim();
                    const chip = document.createElement('button');
                    chip.type = 'button';
                    chip.dataset.removeFilter = name;
                    chip.setAttribute('aria-label', 'Remove filter ' + label);
                    const text = document.createElement('span');
                    text.textContent = label;
                    chip.append(text, ' ×');
                    chips.append(chip);
                }
                const reset = filters.querySelector('[data-franchise-reset]');
                reset.hidden = !applied.length;
                const all = new URL(url);
                filterNames.forEach(name => all.searchParams.delete(name));
                reset.href = path(all) + '#franchise-releases-title';
                const term = values.f_q.toLowerCase();
                let shown = 0;
                rows.forEach(row => {
                    const matches = (!term || row.dataset.title.toLowerCase().includes(term))
                        && (!values.f_monitor || row.dataset.monitor === values.f_monitor)
                        && (!values.f_type || row.dataset.format === values.f_type)
                        && (!values.f_status || row.dataset.states.split(/\s+/).includes(values.f_status))
                        && (!values.f_hide_unfollowed || row.dataset.followed === 'true');
                    row.hidden = !matches;
                    if (matches) shown++;
                });
                sections.forEach(section => {
                    const visible = section.querySelectorAll('[data-franchise-release]:not([hidden])').length;
                    section.hidden = visible === 0;
                    const count = section.querySelector('[data-storyline-count]');
                    if (count) {
                        const total = Number(count.dataset.storylineCount);
                        const matching = visible < total ? `${visible} of ` : '';
                        count.textContent = `${matching}${total} release${total === 1 ? '' : 's'}`;
                        if (visible && applied.length) section.open = true;
                    }
                });
                filters.querySelector('[data-franchise-count]').textContent = `${shown} of ${rows.length} releases`;
                const empty = titlePage.querySelector('[data-franchise-empty]');
                empty.hidden = shown > 0;
                empty.textContent = applied.length === 1 && values.f_status === 'missing'
                    ? 'No releases have missing episodes right now.'
                    : 'No releases match these filters.';
                if (update) {
                    history.replaceState(history.state, '', url.pathname + url.search);
                    tabs.forEach(a => { const destination = new URL(url); destination.searchParams.set('tab', a.dataset.titleTab); a.href = destination.pathname + destination.search; });
                }
            }
            if (filters) {
                filters.addEventListener('input', () => filterReleases(true));
                filters.addEventListener('submit', e => { e.preventDefault(); filterReleases(true); });
                filters.addEventListener('click', event => {
                    const remove = event.target.closest('[data-remove-filter], [data-franchise-reset]');
                    if (!remove || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
                    event.preventDefault();
                    const name = remove.dataset.removeFilter;
                    for (const key of name ? [name] : filterNames) {
                        const control = filters.elements[key];
                        if (control instanceof RadioNodeList) control[0].checked = true;
                        else if (control.type === 'checkbox') control.checked = false;
                        else control.value = '';
                    }
                    filterReleases(true);
                    (filters.querySelector('[data-remove-filter]') || filters.elements.f_q).focus({preventScroll: true});
                });
                filterReleases(false);
            }
            function enhance() {
                let options = {}; try { options = JSON.parse(localStorage.getItem('ryokan.libraryDisplay.v1')) || {}; } catch { /* optional */ }
                document.querySelectorAll('[data-summary-part]').forEach(p => { p.hidden = options[p.dataset.summaryPart] === false; });
                document.querySelectorAll('[data-summary-toggle]').forEach(p => { p.checked = options[p.dataset.summaryToggle] !== false; });
                document.querySelectorAll('[data-alias-editor]').forEach(textarea => {
                    if (textarea.dataset.chipsBound) return;
                    textarea.dataset.chipsBound = '1';
                    const editor = document.createElement('div'); editor.className = 'alias-editor';
                    const chips = document.createElement('ul'); chips.className = 'title-chips';
                    const input = document.createElement('input'); input.type = 'text'; input.placeholder = 'Add another title'; input.setAttribute('aria-label', 'New alternate title'); input.maxLength = 512;
                    const add = document.createElement('button'); add.type = 'button'; add.className = 'btn btn-secondary btn-sm'; add.textContent = 'Add title';
                    function names() { return textarea.value.split(/\r?\n/).map(x => x.trim()).filter(Boolean); }
                    function render() {
                        chips.replaceChildren();
                        names().forEach((name, index) => {
                            const li = document.createElement('li'), remove = document.createElement('button');
                            li.append(document.createTextNode(name)); remove.type = 'button'; remove.textContent = '×'; remove.setAttribute('aria-label', 'Remove alternate title ' + name);
                            remove.addEventListener('click', () => { textarea.value = names().filter((_, i) => i !== index).join('\n'); render(); });
                            li.append(remove); chips.append(li);
                        });
                    }
                    function addName() { const name = input.value.trim(), list = names(); if (!name) return; if (!list.some(x => x.toLowerCase() === name.toLowerCase())) list.push(name); textarea.value = list.join('\n'); input.value = ''; render(); }
                    add.addEventListener('click', addName); input.addEventListener('keydown', e => { if (e.key === 'Enter') { e.preventDefault(); addName(); } });
                    editor.append(chips, input, add); textarea.after(editor); textarea.hidden = true; render();
                });
                document.querySelectorAll('#media-requirements-form select[name$="_mode"]').forEach(select => {
                    select.closest('.form-group').querySelectorAll('input, label:not(:first-child), select[name$="_match"]').forEach(el => { if (el !== select && el.getAttribute('for') !== select.id) el.hidden = select.value !== 'require'; });
                });
            }
            const submit = event => {
                const form=event.target;
                if(titlePage && form.querySelector('input[name="future_controls"]')) {
                    const field=form.querySelector('input[name="return_to"]'); if(field) field.value=location.pathname+location.search;
                }
            };
            document.addEventListener('submit',submit,true);
            const change = event => {
                const toggle = event.target.closest('[data-summary-toggle]');
                if (toggle) { let options = {}; try { options = JSON.parse(localStorage.getItem('ryokan.libraryDisplay.v1')) || {}; options[toggle.dataset.summaryToggle] = toggle.checked; localStorage.setItem('ryokan.libraryDisplay.v1', JSON.stringify(options)); } catch { /* optional */ } }
                enhance();
            };
            document.addEventListener('change', change); document.addEventListener('htmx:after:settle', enhance); enhance();
            const previous = read('ryokan.libraryScroll', {})[sourcePath()];
            if (previous && filters) {
                filters.querySelector('[data-filter-options]').open = previous.options;
                for (const group of groups) {
                    const open = previous.groups?.[groupKey(group)];
                    if (typeof open === 'boolean') group.open = open;
                }
            }
            const episode = params.get('episode');
            const row = active === 'episodes' && /^\d+$/.test(episode)
                ? document.getElementById('episode-' + episode) : null;
            if (row) {
                row.dataset.currentEpisode = '';
                if (fromQueue && back && !row.querySelector('[data-context-back]')) {
                    const link = back.cloneNode(true);
                    link.className = 'episode-return';
                    row.querySelector('.ep-col-title').append(link);
                }
            }
            requestAnimationFrame(() => requestAnimationFrame(() => {
                if (!root.isConnected) return;
                if (filters && previous?.ordering && previous.options) {
                    filters.querySelector('[data-filter-options]').open = true;
                    const order = filters.querySelector('input[name=f_order]:checked');
                    order.focus({preventScroll: true});
                    order.labels[0].scrollIntoView({block: 'center'});
                } else if (location.hash) {
                    document.getElementById(location.hash.slice(1))?.scrollIntoView();
                } else if (Number.isFinite(previous?.y)) {
                    scrollTo(0, previous.y);
                } else if (row) {
                    row.focus({preventScroll: true});
                    row.scrollIntoView({block: 'center'});
                } else if (active === 'releases' && filters && (previous?.ordering || !filters.querySelector('[data-franchise-reset]').hidden)) {
                    document.getElementById('franchise-releases-title').scrollIntoView();
                }
            }));
            cleanup = () => {
                mountedRoot = null;
                controller?.abort(); if (timer !== null) clearInterval(timer);
                document.removeEventListener('click', click, true);
                document.removeEventListener('change', change);
                document.removeEventListener('submit',submit,true);
                document.removeEventListener('htmx:after:settle', enhance);
                window.removeEventListener('pagehide', saveScroll);
            };
        },
        unmount() { cleanup(); cleanup = () => {}; }
    };
    window.__ryokanLibraryManagementCleanup = () => cleanup();
    window.ryokanRegisterPageInit('library-management', lifecycle);
    // A boosted body can replace the registration while it is still active.
    // The DOM guard makes this safe after either immediate or deferred mount.
    if (lifecycle.check()) lifecycle.mount();
})();
