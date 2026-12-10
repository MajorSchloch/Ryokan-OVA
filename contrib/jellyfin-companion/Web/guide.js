(function () {
    'use strict';
    const panelClass = 'ryokan-franchise-guide';
    const guid = /^[0-9a-f]{32}$/i;
    let current = [];
    let guide = null;
    let requested = false;
    let scheduled = false;

    function make(tag, text, className) {
        const element = document.createElement(tag);
        if (text) element.textContent = text;
        if (className) element.className = className;
        return element;
    }

    function releaseList(releases, ordered) {
        const list = make(ordered ? 'ol' : 'ul', null, 'ryokan-guide-releases');
        for (const release of releases) {
            const row = make('li');
            if (release.itemId) {
                const link = make('a', release.title, 'ryokan-guide-title');
                link.href = '#/details?id=' + release.itemId.replaceAll('-', '');
                row.append(link);
            } else {
                row.append(make('span', release.title, 'ryokan-guide-title'));
            }

            const meta = make('div', null, 'ryokan-guide-meta');
            meta.append(make('span', release.format, 'ryokan-guide-format'));
            if (release.optional) meta.append(make('span', 'Optional'));
            if (release.relation) meta.append(make('span', release.relation));
            if (release.watched) meta.append(make('span', 'Watched'));
            if (!release.itemId) meta.append(make('span', 'Not in this library'));
            row.append(meta);
            if (release.note) row.append(make('p', release.note, 'ryokan-guide-note'));
            list.append(row);
        }
        return list;
    }

    function nextStep(panel) {
        const next = guide.playback.next;
        if (!next) {
            panel.append(make('p', 'You have finished this watch route.'));
            return;
        }
        const label = next.title + (next.episode ? ' · Episode ' + next.episode : '');
        const row = make('div', null, 'ryokan-guide-next');
        panel.append(row);
        if (!next.itemId) {
            row.append(make('strong', label), make('span', next.hold));
            return;
        }
        const button = make('button', next.positionTicks > 0 ? 'Resume' : 'Watch next', 'raised button-submit emby-button');
        button.type = 'button';
        button.setAttribute('aria-label', button.textContent + ' ' + label);
        const episode = make('a', label, 'ryokan-guide-title');
        episode.href = '#/details?id=' + next.itemId.replaceAll('-', '');
        const status = make('span');
        status.setAttribute('role', 'status');
        button.addEventListener('click', async () => {
            if (button.disabled) return;
            button.disabled = true;
            status.textContent = 'Starting playback…';
            try {
                const url = new URL(current[0].getUrl('RyokanCompanion/Guide/' + current[3] + '/Play'), location.href);
                if (url.origin !== location.origin) throw new Error();
                await current[0].ajax({ url: url.href, type: 'POST' });
                status.textContent = '';
            } catch {
                status.textContent = 'Open the episode link to play it in Jellyfin.';
            } finally {
                button.disabled = false;
            }
        });
        row.append(button, episode, status);
    }

    function sections(panel, label, branches) {
        if (!branches.length) return;
        const group = make('details', null, 'ryokan-guide-branches');
        group.append(make('summary', label));
        for (const branch of branches) {
            group.append(make('h3', branch.title), releaseList(branch.releases, false));
        }
        panel.append(group);
    }

    function render(view, collectionItems) {
        if (!guide || view.querySelector('.' + panelClass)) return;

        const panel = make('section', null, panelClass);
        const heading = make('h2', 'Watch order');
        heading.id = 'ryokan-guide-heading';
        panel.setAttribute('aria-labelledby', heading.id);
        panel.append(heading);
        nextStep(panel);
        if (guide.nativeTvNote) panel.append(make('p', guide.nativeTvNote, 'ryokan-guide-note'));
        const order = make('details', null, 'ryokan-guide-order');
        order.append(make('summary', guide.routeLabel || 'Viewing sequence'));
        if (guide.routeNote) order.append(make('p', guide.routeNote, 'ryokan-guide-note'));
        order.append(releaseList(guide.route, true));
        panel.append(order);
        sections(panel, 'Optional branches', guide.optionalBranches);
        const shown = new Set([...guide.route, ...guide.optionalBranches.flatMap(branch => branch.releases)]
            .map(release => release.releaseId));
        const other = guide.storylines.map(branch => ({ title: branch.title,
            releases: branch.releases.filter(release => !shown.has(release.releaseId)) }));
        sections(panel, 'Other storylines', other.filter(branch => branch.releases.length));
        collectionItems.before(panel);
    }

    function reconcile() {
        const hash = location.hash;
        const id = hash.startsWith('#/details?')
            ? new URLSearchParams(hash.slice('#/details?'.length)).get('id')?.replaceAll('-', '').toLowerCase()
            : null;
        const api = window.ApiClient;
        const next = [api, api?.getCurrentUserId?.(), api?.accessToken?.(), id];

        if (next.some((value, index) => value !== current[index])) {
            current = next;
            guide = null;
            requested = false;
            document.querySelectorAll('.' + panelClass).forEach(panel => panel.remove());
        }

        if (!guid.test(id || '') || !next[1] || !next[2]) return;

        const view = Array.from(document.querySelectorAll('#itemDetailPage:not(.hide)')).find(page => {
            const button = page.querySelector('.mainDetailButtons .btnPlaystate[data-id]');
            return button?.getAttribute('data-id').replaceAll('-', '').toLowerCase() === id;
        });
        const collectionItems = view?.querySelector('.detailPagePrimaryContent .collectionItems');
        if (!collectionItems) return;

        if (guide) {
            render(view, collectionItems);
            return;
        }

        if (requested || typeof api.ajax !== 'function' || typeof api.getUrl !== 'function') return;

        const identity = current;
        requested = true;
        const url = new URL(api.getUrl('RyokanCompanion/Guide/' + id), location.href);
        if (url.origin !== location.origin) return;

        api.ajax({ url: url.href, type: 'GET', dataType: 'json', cache: false }).then(result => {
            if (current !== identity) return;
            guide = result;
            schedule();
        }).catch(() => {
            // Regular Jellyfin items have no franchise panel.
        });
    }

    function schedule() {
        if (scheduled) return;
        scheduled = true;
        requestAnimationFrame(() => {
            scheduled = false;
            reconcile();
        });
    }

    window.addEventListener('hashchange', schedule);
    window.addEventListener('pageshow', schedule);
    document.addEventListener('viewshow', event => {
        if (event.target?.id === 'itemDetailPage' && guide) {
            current = [];
        }
        schedule();
    }, true);
    new MutationObserver(schedule).observe(document.body, {
        childList: true, subtree: true, attributes: true, attributeFilter: ['class', 'data-id']
    });
    schedule();
})();
