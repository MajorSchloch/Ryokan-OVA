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
            if (release.relation) meta.append(make('span', release.relation));
            if (release.watched) meta.append(make('span', 'Watched'));
            if (!release.itemId) meta.append(make('span', 'Not in this library'));
            row.append(meta);
            if (release.note) row.append(make('p', release.note, 'ryokan-guide-note'));
            list.append(row);
        }
        return list;
    }

    function render(view, collectionItems) {
        if (!guide || view.querySelector('.' + panelClass)) return;

        const panel = make('section', null, panelClass);
        const order = make('details', null, 'ryokan-guide-order');
        const storylines = guide.storylines || [];
        const summary = make('summary', storylines.length ? 'Storylines' : 'Watch order');
        summary.id = 'ryokan-guide-heading';
        panel.setAttribute('aria-labelledby', summary.id);
        panel.append(order);
        order.append(summary);
        if (storylines.length) {
            if (guide.route.length) {
                const route = make('details', null, 'ryokan-guide-section');
                route.append(make('summary', guide.routeLabel || 'Watch sequence'));
                if (guide.routeNote) route.append(make('p', guide.routeNote, 'ryokan-guide-note'));
                route.append(releaseList(guide.route, true));
                order.append(route);
            }
            for (const storyline of storylines) {
                const section = make('details', null, 'ryokan-guide-section');
                section.append(make('summary', storyline.title), releaseList(storyline.releases, false));
                if (storylines.length === 1 && !guide.route.length) section.open = true;
                order.append(section);
            }
        } else {
            if (guide.routeNote) order.append(make('p', guide.routeNote, 'ryokan-guide-note'));
            order.append(releaseList(guide.route, true));
        }

        if (guide.optionalBranches.length) {
            const branches = make('details', null, 'ryokan-guide-branches');
            branches.append(make('summary', 'Optional branches'));
            for (const branch of guide.optionalBranches) {
                branches.append(make('h3', branch.title), releaseList(branch.releases, false));
            }
            order.append(branches);
        }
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
    document.addEventListener('viewshow', schedule, true);
    new MutationObserver(schedule).observe(document.body, {
        childList: true, subtree: true, attributes: true, attributeFilter: ['class', 'data-id']
    });
    schedule();
})();
