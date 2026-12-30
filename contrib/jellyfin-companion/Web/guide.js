(function () {
    'use strict';
    const panelClass = 'ryokan-franchise-guide';
    const guid = /^[0-9a-f]{32}$/i;
    let current = [];
    let guide = null;
    let availability = null;
    let refreshing = false;
    let requested = false;
    let scheduled = false;
    let panelNumber = 0;

    function make(tag, text, className) {
        const element = document.createElement(tag);
        if (text) element.textContent = text;
        if (className) element.className = className;
        return element;
    }

    // Play All follows the viewer's Jellyfin queue. Watch next can stop
    // earlier, so keep its button and any suggested alternatives separate.
    function continuation(after, inOrder = false) {
        const block = make('div', null, 'ryokan-continuation');
        // In Order the next row already names the release and its status.
        if (after.missing && !(inOrder && after.missingReason)) {
            const reason = after.missingReason || (after.title ? 'Missing' : 'Not available');
            block.append(make('div', reason + ' · ' + after.missing, 'ryokan-guide-gap'));
        }
        if (after.waiting && !inOrder) block.append(make('div', after.waiting, 'ryokan-continuation-extra'));
        if (after.guideTitle) block.append(make('div', 'Guide · ' + after.guideTitle));
        for (const extra of after.optionalBefore) block.append(make('div', extra, 'ryokan-continuation-extra'));
        const line = make('div');
        line.append(make('span', 'Play All', 'ryokan-continuation-label'),
            after.title ? ' → ' + after.title : ' stops here');
        if (after.outsideGuide) line.append(make('span', ' · Outside the guide', 'ryokan-continuation-extra'));
        block.append(line);
        return block;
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
            if (!release.itemId) meta.append(make('span', release.availability || 'Unavailable', 'ryokan-guide-status'));
            row.append(meta);
            for (const gap of release.gaps || []) {
                const range = gap.throughEpisode ? 'Episodes ' + gap.episode + '–' + gap.throughEpisode : 'Episode ' + gap.episode;
                row.append(make('p', range + ' · ' + gap.hold, 'ryokan-guide-gap'));
            }
            if (release.note) row.append(make('p', release.note, 'ryokan-guide-note'));
            const after = release.afterSeason;
            if (after && (after.missing || after.waiting || after.guideTitle || after.outsideGuide || after.optionalBefore.length)) {
                row.append(continuation(after, ordered));
            }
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
            if (guide.afterSeason) panel.append(continuation(guide.afterSeason));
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
        if (guide.afterSeason) {
            const single = ['Movie', 'Special'].includes(guide.nextRelease?.format);
            panel.append(make('h3', single ? 'After this release' : 'After this season'), continuation(guide.afterSeason));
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
            const optional = guide.optionalBranches.every(branch => branch.releases.every(release => release.optional));
            appendBranches(branches, optional ? 'Optional branches' : 'Related releases', guide.optionalBranches);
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

    function episodeRange({ first, last, total }) {
        const range = first === last ? 'Episode ' + first : 'Episodes ' + first + '–' + last;
        return range + (total ? ' of ' + total : '');
    }

    function airingLabel(airing) {
        if (!airing) return null;
        const { episode, at, date } = airing;
        const when = new Date(at ? at * 1000 : date + 'T00:00:00Z');
        if (!Number.isFinite(when.getTime()) || (at ? when <= Date.now() : date < new Date().toISOString().slice(0, 10))) return null;
        // A provider calendar day has no time zone. Only localise an instant.
        const format = at ? { dateStyle: 'medium', timeStyle: 'short' } : { dateStyle: 'medium', timeZone: 'UTC' };
        return 'Episode ' + episode + ' · ' + when.toLocaleString(undefined, format);
    }

    function renderAvailability(view, items) {
        if (!availability || view.querySelector('.ryokan-availability')) return;
        const { available, total, upcoming, nextAiring, label, releases } = availability;
        const row = make('div', null, 'ryokan-availability');
        const count = total ? available + ' of ' + total : String(available);
        const episodes = (total ?? available) === 1 ? ' episode available' : ' episodes available';
        const status = [releases === 1 && label, count + episodes, upcoming && upcoming + ' upcoming'];
        row.append(make('span', status.filter(Boolean).join(' · ')));
        const airing = airingLabel(nextAiring);
        if (airing) {
            const when = make('span', null, 'ryokan-availability-airing');
            const icon = make('span', 'event', 'material-icons');
            icon.setAttribute('aria-hidden', 'true');
            when.append(icon, make('span', ['Next airing', releases > 1 && label, airing].filter(Boolean).join(' · ')));
            row.append(when);
        }
        (view.querySelector('.' + panelClass) || items).before(row);
    }

    function renderCounter(data) {
        const { first, last, total, remaining, available, upcoming, nextGap } = data;
        const node = make('button', null, 'ryokan-counter');
        node.type = 'button';
        node.setAttribute('aria-expanded', 'false');
        const parts = [];
        if (total > 1) parts.push(remaining ? remaining + ' left' : 'Season finale');
        if (remaining || upcoming) {
            parts.push(total && available === remaining ? 'All available' : available + ' available');
        }
        if (upcoming) parts.push(upcoming + ' upcoming');
        const hint = nextGap && !(nextGap === 'upcoming' && upcoming && !available)
            ? 'Next episode ' + nextGap : '';
        const caption = [...parts, hint].filter(Boolean).join(' · ');
        if (!caption && !data.afterSeason) return null;
        node.setAttribute('aria-label', total === 1 ? 'Watch order' : [episodeRange(data), caption || 'Watch order'].join(' · '));
        if (total > 1 && total <= 26) {
            const ticks = make('span', null, 'ryokan-counter-ticks');
            for (let n = 1; n <= total; n++) {
                ticks.append(make('i', null, n < first ? 'before' : n <= last ? 'current' : null));
            }
            node.append(ticks);
        }
        if (parts.length) {
            const counts = make('span', parts[0], 'ryokan-counter-counts');
            if (parts.length > 1) counts.append(make('span', ' · ' + parts.slice(1).join(' · '), 'ryokan-counter-more'));
            node.append(counts);
        }
        if (hint) node.append(make('span', hint, 'ryokan-counter-pending'));
        if (!caption) node.append(make('span', 'Watch order'));
        node.addEventListener('click', event => {
            event.stopPropagation();
            if (counterInfo) closeCounterInfo();
            else openCounterInfo();
        });
        return node;
    }

    // One read-only disclosure, outside the fading player controls. Never
    // initiate playback, fetch a second guide or change the native queue.
    let counterInfo = null;
    function closeCounterInfo() {
        counterInfo?.remove();
        counterInfo = null;
        counter?.removeAttribute('aria-controls');
        counter?.setAttribute('aria-expanded', 'false');
    }

    function openCounterInfo(focus = true) {
        const data = counterData;
        const { total, remaining, available, upcoming, nextGap, nextPlayable, afterSeason } = data;
        const panel = make('section', null, 'ryokan-counter-info');
        panel.id = 'ryokan-counter-info';
        panel.setAttribute('aria-label', 'Episode details');
        const close = make('button', '×', 'ryokan-counter-close');
        close.type = 'button';
        close.setAttribute('aria-label', 'Close episode details');
        close.addEventListener('click', () => {
            closeCounterInfo();
            counter?.focus({ preventScroll: true });
        });
        panel.addEventListener('click', event => event.stopPropagation());
        panel.append(close, make('strong', total === 1 ? 'After this release' : episodeRange(data)));
        const line = [total && remaining === available ? 'All available' : available + ' available'];
        if (upcoming) line.push(upcoming + ' upcoming');
        const other = remaining - available - upcoming;
        if (total && other > 0) line.push(other + ' unavailable');
        if (total !== 1 && (total || available || upcoming)) {
            panel.append(make('div', total && !remaining ? 'Season finale' :
                (total ? remaining + ' left · ' : '') + line.join(' · '), 'ryokan-counter-summary'));
        }
        function row(label, value) {
            const row = make('div', null, 'ryokan-counter-row');
            row.append(make('span', label), make('div', value));
            panel.append(row);
        }
        if (nextPlayable) row('Up next', 'Episode ' + nextPlayable + ' · Available');
        else if (nextGap && nextGap !== 'upcoming') row('Next episode', nextGap === 'pending' ? 'Pending verification or download' : 'Unavailable');
        const airing = airingLabel(data.nextAiring);
        if (airing || upcoming) row('Next airing', airing || 'Date not confirmed');
        if (afterSeason) {
            const order = make('div', null, 'ryokan-counter-row');
            if (total !== 1) order.append(make('span', 'After this season'));
            order.append(continuation(afterSeason));
            panel.append(order);
        }

        counterInfo = panel;
        counter.setAttribute('aria-expanded', 'true');
        counter.setAttribute('aria-controls', panel.id);
        (document.fullscreenElement || document.body).append(panel);
        const bounds = counter.getBoundingClientRect();
        panel.style.left = Math.max(10, Math.min(bounds.left, innerWidth - panel.offsetWidth - 10)) + 'px';
        panel.style.top = Math.max(10, Math.min(bounds.bottom + 6, innerHeight - panel.offsetHeight - 10)) + 'px';
        if (focus) close.focus({ preventScroll: true });
    }

    function dismissCounter(event) {
        if (!counterInfo) return;
        event.preventDefault();
        event.stopPropagation();
        closeCounterInfo();
        counter?.focus({ preventScroll: true });
    }
    document.addEventListener('keydown', event => {
        if (['Escape', 'BrowserBack', 'GoBack'].includes(event.key) || event.keyCode === 461) dismissCounter(event);
    }, true);
    document.addEventListener('command', event => {
        if (['back', 'cancel'].includes(event.detail?.command)) dismissCounter(event);
    }, true);
    document.addEventListener('pointerdown', event => {
        if (counterInfo && !counterInfo.contains(event.target) && !counter.contains(event.target)) closeCounterInfo();
    }, true);
    window.addEventListener('resize', closeCounterInfo);
    document.addEventListener('fullscreenchange', closeCounterInfo);

    // The local video controls carry the playing item ID, including during
    // autoplay. A hidden details page or a cast session can point elsewhere.
    let counterKey = [];
    let counter = null;
    let counterData = null;
    let refreshAt = 0;
    let compactTitle = null;
    let mobileTitle = null;

    function clearCounter() {
        closeCounterInfo();
        mobileTitle?.remove();
        mobileTitle = null;
        compactTitle?.remove();
        compactTitle = null;
        counter?.remove();
        counter = counterData = null;
    }

    // Keep React's original title intact. Only substitute the exact playback
    // prefix for this series and episode. Never edit a title containing "S1".
    function mountCounter(title) {
        const { compactSeriesName, seasonLabel, first, last } = counterData;
        const series = compactSeriesName || seasonLabel?.series;
        const slot = seasonLabel?.slot ?? 1;
        const span = first + (first === last ? '' : '-' + last);
        const prefix = series + ' - S' + slot + ':E' + span;
        const text = title.textContent;
        const suffix = text.slice(prefix.length);
        const number = n => String(n).padStart(2, '0');
        const display = seasonLabel ? 'S' + seasonLabel.number + ':E' + span
            : 'E' + number(first) + (first === last ? '' : '–' + number(last));
        if (series && text.startsWith(prefix) && (!suffix || suffix.startsWith(' - ') || suffix.startsWith(' ('))) {
            const label = series + ' - ' + display;
            const shown = suffix === ' - ' + series + ' S' + number(slot) + 'E' + number(first) ? label : label + suffix;
            compactTitle ??= make('span', null, title.className + ' ryokan-compact-title');
            if (compactTitle.textContent !== shown) compactTitle.textContent = shown;
            if (compactTitle.previousElementSibling !== title) title.after(compactTitle);
        } else {
            compactTitle?.remove();
            compactTitle = null;
        }
        const anchor = compactTitle || title;
        // Keep the number visible ahead of the ellipsis on a phone. Match
        // only Jellyfin's playback prefix, including the exact file span.
        const match = /^(.+?) - (S(\d+):E(\d+)(?:-(\d+))?)(?= - | \(|$)/.exec(text);
        if (match && Number(match[4]) === first && Number(match[5] ?? match[4]) === last) {
            const code = compactTitle ? display : match[2];
            const rest = text.slice(match[0].length);
            const name = rest.startsWith(' - ') ? rest.slice(3).trim() : '';
            const placeholder = match[1] + ' S' + match[3].padStart(2, '0') + 'E' + match[4].padStart(2, '0');
            const label = name && name !== placeholder ? name : match[1];
            mobileTitle ??= make('span', null, title.className + ' ryokan-mobile-title');
            if (mobileTitle.textContent !== code + label) {
                mobileTitle.replaceChildren(make('b', code), make('span', label));
            }
            mobileTitle.title = compactTitle?.textContent || text;
            mobileTitle.setAttribute('aria-label', mobileTitle.title);
            if (mobileTitle.previousElementSibling !== anchor) anchor.after(mobileTitle);
        } else {
            mobileTitle?.remove();
            mobileTitle = null;
        }
        const preceding = mobileTitle || anchor;
        if (counter && counter.previousElementSibling !== preceding) preceding.after(counter);
    }

    function reconcileCounter(api, viewer, token) {
        if (!counterKey.length && !location.hash.startsWith('#/video')) return;
        const video = document.querySelector('video.htmlvideoplayer');
        const id = location.hash.split('?')[0] === '#/video' && video && !video.ended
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
        // A seek can temporarily drop readyState to HAVE_METADATA without
        // changing either the episode or the open disclosure.
        if (video.readyState < 2) {
            if (sameItem && video.readyState === 1) return;
            clearCounter();
            counterKey = [];
            return;
        }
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
            if (sameItem && counterData && JSON.stringify(result) === JSON.stringify(counterData)) return;
            const reopen = !!counterInfo;
            const focused = counterInfo?.contains(document.activeElement);
            clearCounter();
            if (!result) return;
            counterData = result;
            counter = renderCounter(result);
            if (reopen && counter && title.isConnected) {
                mountCounter(title);
                openCounterInfo(focused);
            }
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
            guide = availability = null;
            requested = false;
            document.querySelectorAll('.' + panelClass + ', .ryokan-availability').forEach(panel => panel.remove());
        }

        if (!guid.test(id || '') || !next[1] || !next[2]) return;

        const view = Array.from(document.querySelectorAll('#itemDetailPage:not(.hide)')).find(page => {
            const button = page.querySelector('.mainDetailButtons .btnPlaystate[data-id]');
            return ['Series', 'Season'].includes(button?.dataset.type)
                && button.dataset.id.replaceAll('-', '').toLowerCase() === id;
        });
        const collectionItems = view?.querySelector('.detailPagePrimaryContent .collectionItems');
        if (!collectionItems) return;

        if (guide || availability) {
            renderAvailability(view, collectionItems);
            render(view, collectionItems);
            return;
        }

        if (requested || typeof api.ajax !== 'function' || typeof api.getUrl !== 'function') return;

        const identity = current;
        requested = true;
        const url = new URL(api.getUrl('RyokanCompanion/Overview/' + id), location.href);
        if (url.origin !== location.origin) return;

        api.ajax({ url: url.href, type: 'GET', dataType: 'json', cache: false }).then(result => {
            if (current !== identity) return;
            guide = result?.guide;
            availability = result?.summary;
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
    // A transfer can finish while this page stays open. Refresh only incomplete
    // pages. Preserve the active tab and keyboard navigation.
    setInterval(async () => {
        if (counterKey.length && !document.hidden && Date.now() >= refreshAt) schedule();
        const panel = document.querySelector('.' + panelClass);
        const row = document.querySelector('.ryokan-availability');
        const incomplete = availability && availability.available !== availability.total;
        if (refreshing || document.hidden || !(incomplete || guide?.playback.next?.hold
            || guide?.route.some(r => r.gaps?.length || r.availability && !r.itemId))) return;
        const view = (panel || row)?.closest('#itemDetailPage:not(.hide)');
        const items = view?.querySelector('.detailPagePrimaryContent .collectionItems');
        if (!items) return;
        const identity = current;
        refreshing = true;
        try {
            const url = new URL(identity[0].getUrl('RyokanCompanion/Overview/' + identity[3]), location.href);
            if (url.origin !== location.origin) return;
            const result = await identity[0].ajax({ url: url.href, type: 'GET', dataType: 'json', cache: false });
            if (current !== identity || !items.isConnected || view.classList.contains('hide')) return;
            if (JSON.stringify(result?.summary) !== JSON.stringify(availability)) {
                availability = result?.summary;
                row?.remove();
                renderAvailability(view, items);
            }
            if (JSON.stringify(result?.guide) === JSON.stringify(guide)) return;
            guide = result?.guide;
            if (!panel || !guide) {
                panel?.remove();
                render(view, items);
                return;
            }
            const details = panel.querySelector('details');
            const active = panel.querySelector('[aria-selected="true"]')?.textContent;
            const focused = panel.contains(document.activeElement);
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
        finally { refreshing = false; }
    }, 60000);
    document.addEventListener('viewshow', event => {
        if (event.target?.id === 'itemDetailPage' && (guide || availability)) {
            current = [];
        }
        schedule();
    }, true);
    new MutationObserver(schedule).observe(document.body, {
        childList: true, subtree: true, characterData: true, attributes: true, attributeFilter: ['class', 'data-id', 'data-type']
    });
    schedule();
})();
