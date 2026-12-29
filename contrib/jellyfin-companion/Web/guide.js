(function () {
    'use strict';
    const panelClass = 'ryokan-franchise-guide';
    const guid = /^[0-9a-f]{32}$/i;
    let current = [];
    let guide = null;
    let requested = false;
    let scheduled = false;
    let panelNumber = 0;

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
            const title = release.displayTitle || release.title;
            if (release.itemId) {
                const link = make('a', title, 'ryokan-guide-title');
                link.href = '#/details?id=' + release.itemId.replaceAll('-', '');
                row.append(link);
            } else {
                row.append(make('span', title, 'ryokan-guide-title'));
            }

            const meta = make('div', null, 'ryokan-guide-meta');
            meta.append(make('span', release.format, 'ryokan-guide-format'));
            if (release.optional) meta.append(make('span', 'Optional'));
            if (release.relation) meta.append(make('span', release.relation));
            if (release.watched && !release.gaps?.length) meta.append(make('span', 'Watched'));
            if (!release.itemId) meta.append(make('span', 'Not in this library'));
            row.append(meta);
            for (const gap of release.gaps || []) {
                const range = gap.throughEpisode ? 'Episodes ' + gap.episode + '–' + gap.throughEpisode : 'Episode ' + gap.episode;
                row.append(make('p', range + ' · ' + gap.hold, 'ryokan-guide-gap'));
            }
            if (release.note) row.append(make('p', release.note, 'ryokan-guide-note'));
            list.append(row);
        }
        return list;
    }

    function description(release, episode) {
        const parts = [release?.format];
        if (episode && !(release?.format === 'Movie' && episode === 1)) parts.push('Episode ' + episode);
        const minutes = Math.round(release?.runtimeTicks / 600000000);
        if (minutes > 0) parts.push(minutes + ' min');
        return parts.filter(Boolean).join(' · ');
    }

    function choiceLink(id, title, meta, showArrow) {
        const link = make('a', null, 'ryokan-guide-choice');
        link.href = '#/details?id=' + id.replaceAll('-', '');
        link.append(make('span', title, 'ryokan-guide-title'));
        if (meta) link.append(make('span', meta, 'ryokan-guide-choice-info'));
        if (showArrow) {
            const arrow = make('span', '›', 'ryokan-guide-open');
            arrow.setAttribute('aria-hidden', 'true');
            link.append(arrow);
        }
        return link;
    }

    function nextStep(panel, guide, identity) {
        const next = guide.playback.next;
        if (!next) {
            panel.append(make('p', 'You have finished this watch route.'));
            return;
        }
        const title = guide.nextRelease?.title || next.title;
        const info = description(guide.nextRelease, next.episode);
        const label = [title, info].filter(Boolean).join(' · ');
        const row = make('div', null, 'ryokan-guide-next');
        panel.append(row);
        if (!next.itemId) {
            row.append(make('strong', label), make('span', next.hold));
            if (next.episode) panel.append(make('p', 'Watch next stops here until this episode is playable.',
                'ryokan-guide-note'));
            const later = guide.availableStart;
            if (later) {
                const choice = make('div', null, 'ryokan-guide-extras');
                choice.append(make('h3', 'Open the next available release'),
                    choiceLink(later.itemId, later.title, description(later, 1), true));
                panel.append(choice);
            }
            return;
        }
        const button = make('button', next.positionTicks > 0 ? 'Resume' : 'Watch next', 'raised button-submit emby-button');
        button.type = 'button';
        button.setAttribute('aria-label', button.textContent + ' ' + label);
        const episode = choiceLink(next.itemId, title, info, false);
        const status = make('span');
        status.setAttribute('role', 'status');
        button.addEventListener('click', async () => {
            if (button.disabled || current !== identity) return;
            button.disabled = true;
            status.textContent = 'Starting playback…';
            try {
                const url = new URL(identity[0].getUrl('RyokanCompanion/Guide/' + identity[3] + '/Play'), location.href);
                if (url.origin !== location.origin) throw new Error();
                await identity[0].ajax({ url: url.href, type: 'POST' });
                status.textContent = '';
            } catch {
                status.textContent = 'Open the episode link to play it in Jellyfin.';
            } finally {
                button.disabled = false;
            }
        });
        row.append(episode, button, status);
        if (guide.optionalBeforeNext?.length) {
            const extras = make('div', null, 'ryokan-guide-extras');
            extras.append(make('h3', 'Optional before continuing'));
            for (const bonus of guide.optionalBeforeNext) {
                extras.append(choiceLink(bonus.itemId, bonus.title, description(bonus), true));
            }
            panel.append(extras);
        }
    }

    function appendBranches(panel, label, branches) {
        if (!branches.length) return;
        panel.append(make('h3', label));
        for (const branch of branches) {
            panel.append(make('h4', branch.title), releaseList(branch.releases, false));
        }
    }

    function renderTabs(details, prefix, guide, identity) {
        const tablist = make('div', null, 'ryokan-guide-tabs');
        tablist.setAttribute('role', 'tablist');
        tablist.setAttribute('aria-label', 'Watch guide');
        details.append(tablist);
        const tabs = [];
        const panels = [];
        function select(index) {
            tabs.forEach((tab, i) => {
                const active = i === index;
                tab.setAttribute('aria-selected', String(active));
                tab.tabIndex = active ? 0 : -1;
                panels[i].hidden = !active;
            });
        }
        function addTab(key, label) {
            const index = tabs.length;
            const tab = make('button', label, 'ryokan-guide-tab');
            tab.type = 'button';
            tab.id = prefix + '-' + key;
            tab.setAttribute('role', 'tab');
            const panel = make('div', null, 'ryokan-guide-content');
            panel.id = tab.id + '-panel';
            panel.setAttribute('role', 'tabpanel');
            panel.setAttribute('aria-labelledby', tab.id);
            panel.tabIndex = 0;
            tab.setAttribute('aria-controls', panel.id);
            tab.addEventListener('click', () => select(index));
            tabs.push(tab);
            panels.push(panel);
            tablist.append(tab);
            details.append(panel);
            return panel;
        }

        const order = addTab('order', 'Order');
        order.append(make('h3', guide.routeLabel || 'Viewing sequence'));
        if (guide.routeNote) order.append(make('p', guide.routeNote, 'ryokan-guide-note'));
        order.append(releaseList(guide.route, true));
        const upNext = addTab('next', 'Up next');
        nextStep(upNext, guide, identity);
        if (guide.nativeTvNote) upNext.append(make('p', guide.nativeTvNote, 'ryokan-guide-note'));

        const shown = new Set([...guide.route, ...guide.optionalBranches.flatMap(branch => branch.releases)]
            .map(release => release.releaseId));
        const other = guide.storylines.map(branch => ({ title: branch.title,
            releases: branch.releases.filter(release => !shown.has(release.releaseId)) }))
            .filter(branch => branch.releases.length);
        if (guide.optionalBranches.length || other.length) {
            const branches = addTab('branches', 'Branches');
            appendBranches(branches, 'Optional branches', guide.optionalBranches);
            appendBranches(branches, 'Other storylines', other);
        }
        select(0);
        tablist.addEventListener('keydown', event => {
            let index = tabs.indexOf(event.target);
            if (index < 0) return;
            switch (event.key) {
                case 'ArrowLeft':
                case 'ArrowRight': {
                    const rtl = getComputedStyle(tablist).direction === 'rtl';
                    const delta = (event.key === 'ArrowRight') !== rtl ? 1 : -1;
                    index = (index + delta + tabs.length) % tabs.length;
                    break;
                }
                case 'Home': index = 0; break;
                case 'End': index = tabs.length - 1; break;
                default: return;
            }
            event.preventDefault();
            event.stopPropagation();
            select(index);
            tabs[index].focus();
        });
    }

    function render(view, collectionItems) {
        if (!guide || view.querySelector('.' + panelClass)) return;
        const panel = make('section', null, panelClass);
        panel.setAttribute('aria-label', 'Watch order');
        const details = make('details');
        const summary = make('summary', null, 'focusable');
        summary.tabIndex = 0;
        const count = guide.route.length;
        summary.append(make('span', 'Watch order', 'ryokan-guide-heading'),
            make('span', count + (count === 1 ? ' release in order' : ' releases in order'), 'ryokan-guide-count'));
        const blocked = guide.playback.next;
        if (blocked?.episode && !blocked.itemId) {
            summary.append(make('span', 'Episode ' + blocked.episode + ' · ' + blocked.hold, 'ryokan-guide-gap'));
        }
        details.append(summary);
        const prefix = 'ryokan-guide-' + ++panelNumber;
        const identity = current;
        const pageGuide = guide;
        details.addEventListener('toggle', () => {
            if (details.open && !details.querySelector('[role="tablist"]') && current === identity) {
                renderTabs(details, prefix, pageGuide, identity);
            }
        });

        function close(event) {
            if (!details.open) return;
            event.preventDefault();
            event.stopPropagation();
            details.open = false;
            summary.focus();
        }
        details.addEventListener('keydown', event => {
            if (['Escape', 'BrowserBack', 'GoBack'].includes(event.key) || event.keyCode === 461) close(event);
        });
        details.addEventListener('command', event => {
            if (['back', 'cancel'].includes(event.detail?.command)) close(event);
        });
        panel.append(details);
        collectionItems.before(panel);
    }

    function renderCounter({ first, last, total, remaining, available, upcoming, nextGap }) {
        const node = make('span', null, 'ryokan-counter');
        const range = first === last ? 'Episode ' + first : 'Episodes ' + first + '–' + last;
        const parts = [];
        if (total) parts.push(remaining ? remaining + ' left' : 'Season finale');
        if (remaining || upcoming) {
            parts.push(total && available === remaining ? 'All available' : available + ' available');
        }
        if (upcoming) parts.push(upcoming + ' upcoming');
        const hint = nextGap && !(nextGap === 'upcoming' && upcoming && !available)
            ? 'Next episode ' + nextGap : '';
        const caption = [...parts, hint].filter(Boolean).join(' · ');
        if (!caption) return null; // Only the shorter title is known.
        node.title = range + (total ? ' of ' + total : '') + ' · ' + caption;
        node.setAttribute('role', 'img');
        node.setAttribute('aria-label', node.title);
        if (total && total <= 26) {
            const ticks = make('span', null, 'ryokan-counter-ticks');
            for (let n = 1; n <= total; n++) {
                ticks.append(make('i', null, n < first ? 'before' : n <= last ? 'current' : null));
            }
            node.append(ticks);
        }
        if (parts.length) node.append(make('span', parts.join(' · '), 'ryokan-counter-counts'));
        if (hint) node.append(make('span', hint, 'ryokan-counter-pending'));
        return node;
    }

    // The local video controls carry the playing item ID, including during
    // autoplay. A hidden details page or a cast session can point elsewhere.
    let counterKey = [];
    let counter = null;
    let counterData = null;
    let refreshAt = 0;
    let compactTitle = null;

    function clearCounter() {
        compactTitle?.remove();
        compactTitle = null;
        counter?.remove();
        counter = counterData = null;
    }

    // Keep React's original title intact. Only substitute the exact playback
    // prefix for this series and episode. Never edit a title containing "S1".
    function mountCounter(title) {
        const { compactSeriesName: series, first, last } = counterData;
        const prefix = series + ' - S1:E' + first + (first === last ? '' : '-' + last);
        const text = title.textContent;
        const suffix = text.slice(prefix.length);
        if (series && text.startsWith(prefix) && (!suffix || suffix.startsWith(' - ') || suffix.startsWith(' ('))) {
            const number = n => String(n).padStart(2, '0');
            const label = series + ' - E' + number(first) + (first === last ? '' : '–' + number(last));
            const shown = suffix === ' - ' + series + ' S01E' + number(first) ? label : label + suffix;
            compactTitle ??= make('span', null, title.className + ' ryokan-compact-title');
            if (compactTitle.textContent !== shown) compactTitle.textContent = shown;
            if (compactTitle.previousElementSibling !== title) title.after(compactTitle);
        } else {
            compactTitle?.remove();
            compactTitle = null;
        }
        const anchor = compactTitle || title;
        if (counter && counter.previousElementSibling !== anchor) anchor.after(counter);
    }

    function reconcileCounter(api, viewer, token) {
        if (!counterKey.length && !location.hash.startsWith('#/video')) return;
        const video = document.querySelector('video.htmlvideoplayer');
        const id = location.hash.split('?')[0] === '#/video' && video?.readyState >= 2 && !video.ended
            ? document.querySelector('#videoOsdPage .btnUserRating[data-id]')?.dataset.id.replaceAll('-', '')
            : null;
        const title = document.querySelector('.videoOsd-appBar > p');
        if (!guid.test(id || '') || !viewer || !token || !title) {
            clearCounter();
            counterKey = [];
            return;
        }
        const key = [api, viewer, token, id, video];
        const sameItem = key.every((value, i) => value === counterKey[i]);
        if (sameItem) {
            if (counterData) mountCounter(title);
            if (document.hidden || Date.now() < refreshAt) return;
        } else {
            clearCounter();
        }
        refreshAt = Infinity;
        counterKey = key;
        const url = new URL(api.getUrl('RyokanCompanion/Counter/' + id), location.href);
        if (url.origin !== location.origin) return;
        api.ajax({ url: url.href, type: 'GET', dataType: 'json', cache: false }).then(result => {
            if (counterKey !== key) return;
            clearCounter();
            if (!result) return;
            counterData = result;
            counter = renderCounter(result);
            schedule();
        }).catch(() => {
            if (counterKey === key) clearCounter();
        }).finally(() => {
            // Retry a transient miss on a known show without polling films
            // or unrelated libraries. Ignore responses after navigation.
            if (counterKey === key && (counterData || sameItem)) refreshAt = Date.now() + 60000;
        });
    }

    function reconcile() {
        const hash = location.hash;
        const id = hash.startsWith('#/details?')
            ? new URLSearchParams(hash.slice('#/details?'.length)).get('id')?.replaceAll('-', '').toLowerCase()
            : null;
        const api = window.ApiClient;
        const next = [api, api?.getCurrentUserId?.(), api?.accessToken?.(), id];
        reconcileCounter(api, next[1], next[2]);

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
    for (const event of ['loadeddata', 'emptied', 'ended', 'playing']) {
        document.addEventListener(event, schedule, true);
    }
    // A transfer can finish while this page stays open. Refresh only pages
    // with an episode gap. Preserve the active tab and keyboard navigation.
    setInterval(async () => {
        if (counterKey.length && !document.hidden && Date.now() >= refreshAt) schedule();
        const panel = document.querySelector('.' + panelClass);
        if (document.hidden || !panel || !guide ||
            !(guide.playback.next?.hold || guide.route.some(release => release.gaps?.length))) return;
        const identity = current;
        try {
            const url = new URL(identity[0].getUrl('RyokanCompanion/Guide/' + identity[3]), location.href);
            if (url.origin !== location.origin) return;
            const result = await identity[0].ajax({ url: url.href, type: 'GET', dataType: 'json', cache: false });
            if (!result || current !== identity || !panel.isConnected || JSON.stringify(result) === JSON.stringify(guide)) return;
            const details = panel.querySelector('details');
            const active = panel.querySelector('[aria-selected="true"]')?.textContent;
            const focused = panel.contains(document.activeElement);
            const view = panel.closest('#itemDetailPage');
            const items = view?.querySelector('.detailPagePrimaryContent .collectionItems');
            if (!items) return;
            guide = result;
            panel.remove();
            render(view, items);
            const replacement = view.querySelector('.' + panelClass + ' details');
            if (details.open) {
                replacement.open = true;
                replacement.addEventListener('toggle', () => {
                    const tab = Array.from(replacement.querySelectorAll('[role="tab"]')).find(el => el.textContent === active);
                    tab?.click();
                    if (focused) (tab || replacement.querySelector('summary')).focus({ preventScroll: true });
                }, { once: true });
            } else if (focused) replacement.querySelector('summary').focus({ preventScroll: true });
        } catch { /* Retry on the next interval. */ }
    }, 60000);
    document.addEventListener('viewshow', event => {
        if (event.target?.id === 'itemDetailPage' && guide) {
            current = [];
        }
        schedule();
    }, true);
    new MutationObserver(schedule).observe(document.body, {
        childList: true, subtree: true, characterData: true, attributes: true, attributeFilter: ['class', 'data-id']
    });
    schedule();
})();
