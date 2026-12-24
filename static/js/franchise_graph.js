(() => {
    if (window.ryokanFranchiseGraphLoaded) return;
    window.ryokanFranchiseGraphLoaded = true;

    const kinds = new Map([
        ['sequence', ['Prequels and sequels', 'Sequel', 'Prequel']],
        ['side-story', ['Side stories', 'Side story', 'Parent story']],
        ['spin-off', ['Spin-offs', 'Spin-off', 'Parent story']],
        ['recap', ['Recaps', 'Recap', 'Original release']],
        ['alternative', ['Alternate versions', 'Alternate version', 'Alternate version']],
        ['related', ['Other connections', 'Related', 'Related']],
    ]);
    const modes = ['show', 'highlight', 'hide'];
    let mountedRoot, cleanup;

    function html(tag, className = '', text) {
        const element = document.createElement(tag);
        if (className) element.className = className;
        if (text !== undefined) element.textContent = text;
        return element;
    }

    function svg(tag, attributes) {
        const element = document.createElementNS('http://www.w3.org/2000/svg', tag);
        for (const [key, value] of Object.entries(attributes)) element.setAttribute(key, value);
        return element;
    }

    function model(root) {
        const nodes = new Map([...root.querySelectorAll('[data-graph-node]')].map(element => {
            const d = element.dataset;
            return [d.graphNode, {
                id: d.graphNode, title: d.graphTitle, href: d.graphUrl, open: d.graphOpen, date: d.graphDate,
                cover: d.graphCover, role: d.graphRole, note: d.graphStepNote,
                rating: element.querySelector('.provider-rating'),
                next: d.graphNextId,
                step: d.graphStep ? Number(d.graphStep) : NaN,
            }];
        }));
        const edges = [...root.querySelectorAll('[data-graph-edge]')].map(({ dataset: d }) => ({
            from: d.graphFrom, to: d.graphTo, kind: d.graphKind, label: d.graphLabel,
        })).filter(edge => edge.from !== edge.to && nodes.has(edge.from) && nodes.has(edge.to) && kinds.has(edge.kind));
        return { nodes, edges };
    }

    function filtersFrom(url) {
        const filters = new Map();
        for (const value of (url.searchParams.get('relations') || '').split(',')) {
            const [kind, mode] = value.split(':');
            if (kinds.has(kind) && modes.includes(mode) && mode !== 'show') filters.set(kind, mode);
        }
        return filters;
    }

    function graphUrl(url, filters, all) {
        const value = [...kinds.keys()].filter(kind => filters.has(kind)).map(kind => `${kind}:${filters.get(kind)}`).join(',');
        if (value) url.searchParams.set('relations', value);
        else url.searchParams.delete('relations');
        if (all) url.searchParams.set('scope', 'all');
        else url.searchParams.delete('scope');
        return url;
    }

    function graphIdentity(url) {
        for (const key of ['branch', 'relations', 'scope']) url.searchParams.delete(key);
        url.searchParams.sort();
        return url.pathname + url.search;
    }

    function otherEnd(edge, id) { return edge.from === id ? edge.to : edge.from; }
    function direction(edge, id) { return kinds.get(edge.kind)[edge.from === id ? 1 : 2]; }

    function project({ nodes, edges }, ordered, focus, filters, all, previewChronology) {
        const ranked = [...nodes.values()].sort((a, b) => (a.step || Infinity) - (b.step || Infinity));
        const visible = edges.filter(edge => filters.get(edge.kind) !== 'hide');
        const adjacent = new Map([...nodes.keys()].map(id => [id, []]));
        for (const edge of visible) {
            adjacent.get(edge.from).push(edge);
            adjacent.get(edge.to).push(edge);
        }

        // Only the server's exact sequence or guide becomes a watch route.
        const primary = ordered.length ? ordered : all && previewChronology ? ranked : [nodes.get(focus)];
        const rows = new Map(primary.map(node => [node.id, { node, branches: [] }]));
        const outside = [];
        const relatedRow = id => adjacent.get(id).map(edge => rows.get(otherEnd(edge, id))).find(Boolean);
        const focusRow = rows.get(focus) || relatedRow(focus);
        const shown = new Set(rows.keys());
        for (const node of ranked) {
            if (rows.has(node.id)) continue;
            const ties = adjacent.get(node.id);
            const toFocus = ties.some(edge => otherEnd(edge, node.id) === focus);
            const row = (toFocus && focusRow) || relatedRow(node.id);
            const guidedBranch = node.role === 'Optional' && row;
            if (!all && node.id !== focus && !toFocus && !guidedBranch && !ties.some(edge => filters.get(edge.kind) === 'highlight')) continue;
            (row ? row.branches : outside).push(node);
            shown.add(node.id);
        }
        const routeLinks = new Set(ordered.slice(1).map((node, i) => `${ordered[i].id},${node.id}`));
        const wires = visible.filter(edge => {
            if (!shown.has(edge.from) || !shown.has(edge.to)) return false;
            if (all || filters.get(edge.kind) === 'highlight') return true;
            if (edge.kind === 'sequence' && routeLinks.has(`${edge.from},${edge.to}`)) return false;
            return edge.from === focus || edge.to === focus || !rows.has(edge.from) || !rows.has(edge.to);
        });
        return { rows, outside, wires, adjacent };
    }

    function relationTag(edge, reference) {
        const tag = html('span', 'franchise-graph-relation-tag', direction(edge, reference));
        tag.dataset.kind = edge.kind;
        return tag;
    }

    function nodeLink(node, href) {
        const link = html('a');
        link.href = href(node.href);
        link.setAttribute('hx-boost', 'false');
        link.dataset.graphPick = '';
        return link;
    }

    function card(node, focus, tags, href, step) {
        const link = nodeLink(node, href);
        link.className = 'franchise-graph-node';
        link.dataset.releaseId = node.id;
        if (node.id === focus) link.setAttribute('aria-current', 'true');
        if (step) {
            const badge = html('span', 'franchise-graph-step', String(node.step));
            badge.setAttribute('aria-label', `Step ${node.step}`);
            link.append(badge);
        }
        if (node.cover) {
            const image = html('img', 'franchise-graph-cover');
            Object.assign(image, { src: node.cover, alt: '', loading: 'lazy', width: 36, height: 54 });
            link.append(image);
        }
        const copy = html('span', 'franchise-graph-node-copy');
        if (node.role) copy.append(html('span', 'franchise-graph-role', node.role));
        copy.append(html('strong', '', node.title));
        if (node.date || node.rating) {
            const facts = html('small', 'franchise-graph-date', node.date);
            if (node.rating) facts.append(node.date ? ' · ' : '', node.rating.cloneNode(true));
            copy.append(facts);
        }
        if (tags.length) {
            const labels = html('span', 'franchise-graph-relation-tags');
            const shown = new Set();
            for (const [edge, reference] of tags) {
                const key = edge.kind + direction(edge, reference);
                if (shown.has(key)) continue;
                shown.add(key);
                labels.append(relationTag(edge, reference));
            }
            copy.append(labels);
        }
        link.append(copy);
        return link;
    }

    function paintWires(chart, layer, cards, route, wires, filters, focus) {
        const area = chart.getBoundingClientRect();
        if (!area.width || !area.height) return;
        layer.setAttribute('viewBox', `0 0 ${area.width} ${area.height}`);
        const bounds = new Map([...cards].map(([id, link]) => {
            const b = link.getBoundingClientRect();
            return [id, { left: b.left - area.left, right: b.right - area.left,
                top: b.top - area.top, bottom: b.bottom - area.top, y: (b.top + b.bottom) / 2 - area.top }];
        }));
        const defs = svg('defs', {});
        const arrow = svg('marker', {id: 'franchise-graph-direction', viewBox: '0 0 6 6', orient: 'auto', markerWidth: 6, markerHeight: 6, refX: 6, refY: 3, markerUnits: 'userSpaceOnUse'});
        arrow.append(svg('path', { d: 'M 0 0 L 6 3 L 0 6 Z', fill: 'context-stroke' }));
        defs.append(arrow);
        const paths = route.slice(1).map((node, i) => {
            const start = bounds.get(route[i].id), end = bounds.get(node.id);
            return svg('path', { class: 'franchise-graph-route-edge', 'data-graph-route-edge': '',
                d: `M ${start.left + 21} ${start.bottom} V ${end.top}`, 'marker-end': 'url(#franchise-graph-direction)' });
        });
        const edgePaths = wires.map(edge => {
            const a = bounds.get(edge.from), b = bounds.get(edge.to);
            const same = Math.abs(a.left - b.left) < 2;
            const rightward = a.left < b.left;
            const x1 = rightward ? a.right : a.left, x2 = rightward ? b.left : b.right;
            const middle = (x1 + x2) / 2;
            const d = same ? `M ${a.left} ${a.y} H ${Math.max(3, a.left - 8)} V ${b.y} H ${b.left}`
                : `M ${x1} ${a.y} C ${middle} ${a.y} ${middle} ${b.y} ${x2} ${b.y}`;
            const high = filters.get(edge.kind) === 'highlight';
            const near = edge.from === focus || edge.to === focus;
            const group = svg('g', { 'data-kind': edge.kind, class: `franchise-graph-edge${near ? ' is-near-focus' : ''}${high ? ' is-highlighted' : ''}` });
            const path = svg('path', { d });
            if (edge.kind !== 'alternative' && edge.kind !== 'related') path.setAttribute('marker-end', 'url(#franchise-graph-direction)');
            const title = svg('title', {});
            title.textContent = edge.label;
            group.append(title, path);
            return group;
        });
        layer.replaceChildren(defs, ...paths, ...edgePaths);
    }

    function mount(root) {
        const canvas = root.querySelector('[data-graph-canvas]');
        const { nodes, edges } = model(root);
        if (!canvas || !nodes.size) return () => {};
        const originalFocus = nodes.has(root.dataset.graphFocus) ? root.dataset.graphFocus : nodes.keys().next().value;
        const ordered = root.dataset.graphTimeline !== 'premiere'
            ? [...nodes.values()].filter(node => Number.isFinite(node.step)).sort((a, b) => a.step - b.step) : [];
        const identity = graphIdentity(new URL(location.href));
        let focus, filters, all, cards, draw = () => {};
        const toolbar = html('div', 'franchise-graph-tools');
        const filterBox = html('details', 'franchise-graph-filter');
        filterBox.append(html('summary', '', 'Relation filters'));
        const filterGrid = html('div', 'franchise-graph-filter-grid');
        const available = new Set(edges.map(edge => edge.kind));
        const selects = new Map();
        for (const [kind, [name]] of kinds) {
            if (!available.has(kind)) continue;
            const row = html('label', 'franchise-graph-filter-row');
            row.dataset.kind = kind;
            const select = html('select');
            select.dataset.relationFilter = kind;
            for (const value of modes) {
                const option = html('option', '', value[0].toUpperCase() + value.slice(1));
                option.value = value;
                select.append(option);
            }
            selects.set(kind, select);
            row.append(html('span', 'franchise-graph-filter-name', name), select);
            filterGrid.append(row);
        }
        filterBox.append(filterGrid);
        filterBox.hidden = !selects.size;
        const scope = html('label', 'franchise-graph-scope');
        const toggle = html('input');
        toggle.type = 'checkbox';
        toggle.dataset.graphScope = '';
        scope.append(toggle, html('span', '', 'Show all releases and connections'));
        toolbar.append(filterBox, scope);
        const viewport = html('div', 'franchise-graph-viewport');
        viewport.setAttribute('role', 'region');
        viewport.setAttribute('aria-label', 'Franchise graph');
        viewport.tabIndex = 0;
        const chart = html('div', 'franchise-graph-chart');
        const layer = svg('svg', { class: 'franchise-graph-wires', 'aria-hidden': 'true' });
        const grid = html('div', 'franchise-graph-rows');
        chart.append(layer, grid);
        viewport.append(chart);
        const key = html('div', 'franchise-graph-key');
        if (ordered.length) {
            const label = root.dataset.graphTimeline === 'story' ? 'Story chronology' : 'Watch sequence';
            key.append(html('span', 'franchise-graph-key-route', label));
        }
        if (edges.length) key.append(html('span', 'franchise-graph-key-connections', 'Release connections'));
        const jump = html('a', 'franchise-graph-jump', 'Selected release and connections');
        jump.href = '#graph-selected-release';
        jump.setAttribute('hx-boost', 'false');
        canvas.replaceChildren(toolbar, key, viewport, jump);
        canvas.hidden = false;
        root.querySelector('[data-graph-workspace]').classList.add('is-enhanced');
        const get = selector => root.querySelector(selector);
        const href = link => graphUrl(new URL(link, location.href), filters, all);

        function updateControls(current, ties) {
            get('[data-graph-focus-title]').textContent = current.title;
            const position = get('[data-graph-position]');
            const step = ordered.findIndex(node => node.id === focus);
            position.textContent = current.role || (step >= 0 ? `Step ${step + 1} of ${ordered.length}`
                : ordered.length ? 'Outside this route' : '');
            position.hidden = !position.textContent;
            for (const [selector, value] of [['[data-graph-focus-date]', current.date ? `Premiere · ${current.date}` : ''], ['[data-graph-note]', current.note]]) {
                const field = get(selector);
                field.textContent = value || '';
                field.hidden = !value;
            }
            const open = get('[data-graph-focus-link]');
            const target = href(current.open);
            if (target.pathname === '/library/add' && target.searchParams.get('order') === 'branches') {
                target.searchParams.set('branch', focus);
            }
            open.href = target;
            get('[data-graph-direct]').hidden = false;
            get('[data-graph-direct-empty]').hidden = ties.length > 0;
            const direct = get('[data-graph-direct-list]');
            direct.hidden = !ties.length;
            direct.replaceChildren(...ties.map(edge => {
                const peer = nodes.get(otherEnd(edge, focus));
                const row = html('li');
                row.dataset.kind = edge.kind;
                const link = nodeLink(peer, href);
                link.textContent = peer.title;
                row.append(relationTag(edge, focus), link);
                return row;
            }));

            const next = get('[data-graph-next]');
            if (next) {
                const following = nodes.get(current.next);
                next.hidden = !following;
                if (following) {
                    const link = next.querySelector('a');
                    link.href = href(following.href);
                    link.textContent = following.title;
                }
            }
            for (const link of root.querySelectorAll('a[data-graph-timeline-link], a[data-graph-explore]')) {
                const url = href(link.href);
                url.searchParams.set('branch', focus);
                link.href = url;
            }
            const picker = get('[data-graph-picker] select');
            if (picker) picker.value = focus;
            const guideBranch = get('form[action^="/discover/guide"] input[name="branch"]');
            if (guideBranch) guideBranch.value = focus;
            for (const form of root.querySelectorAll('[data-graph-focus-form]')) {
                for (const key of ['relations', 'scope']) {
                    const value = graphUrl(new URL(location.href), filters, all).searchParams.get(key);
                    let input = form.querySelector(`input[name="${key}"]`);
                    if (!input && value) {
                        input = html('input');
                        Object.assign(input, { type: 'hidden', name: key });
                        form.append(input);
                    }
                    if (input) { input.value = value || ''; input.disabled = !value; }
                }
            }
            const external = get('[data-graph-external]');
            const provider = focus.startsWith('-') ? 'mal' : 'anilist';
            const directlyRelated = edges.filter(edge => edge.from === focus || edge.to === focus)
                .map(edge => otherEnd(edge, focus));
            const excluded = [...new Set([focus, ...directlyRelated])]
                .filter(id => !id.startsWith('-')).slice(0, 128).join(',');
            const moreUrl = `/anime/${provider}/${focus.replace('-', '')}/anisearch/relations?exclude=${excluded}`;
            if (external.getAttribute('hx-get') !== moreUrl) {
                external.href = moreUrl;
                external.setAttribute('hx-get', moreUrl);
                const results = get('#discover-anisearch-relations');
                results.replaceWith(results.cloneNode(false));
                window.htmx?.process(external);
            }
        }

        function render(reveal = false, keyboard = false) {
            const projection = project({ nodes, edges }, ordered, focus, filters, all, root.dataset.graphTimeline === 'premiere');
            const { rows, outside, wires, adjacent } = projection;
            const direct = adjacent.get(focus);
            cards = new Map();
            function addCard(node, anchor, main) {
                const connections = adjacent.get(node.id);
                const relevant = connections.filter(edge => {
                    const other = otherEnd(edge, node.id);
                    return node.id !== focus && (other === focus || other === anchor);
                }).map(edge => [edge, otherEnd(edge, node.id)]);
                const link = card(node, focus, main ? [] : relevant, href, main && ordered.length > 0);
                link.classList.toggle('is-highlighted', connections.some(edge => filters.get(edge.kind) === 'highlight'));
                cards.set(node.id, link);
                return link;
            }
            grid.replaceChildren(...[...rows.values()].map(({ node, branches }) => {
                const row = html('div', 'franchise-graph-row');
                row.append(addCard(node, null, true));
                if (branches.length) {
                    const branch = html('div', 'franchise-graph-branches');
                    branch.append(...branches.map(release => addCard(release, node.id, false)));
                    row.append(branch);
                }
                return row;
            }));
            if (outside.length) {
                const rest = html('section', 'franchise-graph-outside');
                rest.append(html('h6', '', 'Other releases'), ...outside.map(node => addCard(node, null, false)));
                grid.append(rest);
            }
            chart.classList.toggle('has-branches', [...rows.values()].some(row => row.branches.length));
            chart.classList.toggle('has-route', ordered.length > 0);
            updateControls(nodes.get(focus), direct);
            draw = () => paintWires(chart, layer, cards, ordered, wires, filters, focus);
            draw();
            const selected = cards.get(focus);
            if (keyboard) selected.focus({preventScroll: true});
            if (reveal) {
                const view = viewport.getBoundingClientRect();
                const b = selected.getBoundingClientRect();
                if (b.top < view.top || b.bottom > view.bottom) viewport.scrollTop += b.top - view.top - 12;
            }
        }

        function restore() {
            const url = new URL(location.href);
            if (graphIdentity(new URL(url)) !== identity || !root.isConnected) return false;
            const id = url.searchParams.get('branch');
            const previous = focus;
            focus = nodes.has(id) ? id : originalFocus;
            filters = filtersFrom(url);
            all = url.searchParams.get('scope') === 'all';
            toggle.checked = all;
            for (const [kind, select] of selects) select.value = filters.get(kind) || 'show';
            render(previous !== focus);
            return true;
        }

        function selectFocus(id, keyboard) {
            if (!nodes.has(id) || id === focus) return;
            const url = href(location.href);
            url.searchParams.set('branch', id);
            history.pushState(history.state, '', url);
            focus = id;
            render(true, keyboard);
        }

        const observer = typeof ResizeObserver === 'function' ? new ResizeObserver(() => draw()) : null;
        observer?.observe(chart);
        const listeners = new AbortController();
        const options = { signal: listeners.signal };
        root.addEventListener('click', event => {
            const link = event.target.closest('a[data-graph-pick][href]');
            if (!link || event.defaultPrevented || event.button !== 0 || event.ctrlKey || event.metaKey || event.altKey || event.shiftKey) return;
            const id = new URL(link.href).searchParams.get('branch');
            if (!nodes.has(id)) return;
            event.preventDefault();
            selectFocus(id, event.detail === 0);
        }, options);
        get('[data-graph-picker]')?.addEventListener('submit', event => {
            event.preventDefault();
            selectFocus(new FormData(event.currentTarget).get('branch'), false);
        }, options);
        toolbar.addEventListener('change', event => {
            const kind = event.target.dataset.relationFilter;
            if (event.target === toggle) all = toggle.checked;
            else if (event.target.value === 'show') filters.delete(kind);
            else if (kinds.has(kind) && modes.includes(event.target.value)) filters.set(kind, event.target.value);
            history.replaceState(history.state, '', href(location.href));
            render();
        }, options);
        window.addEventListener('popstate', restore, options);
        document.addEventListener('htmx:before:history:restore', event => { if (restore()) event.preventDefault(); }, options);
        get('[data-graph-fallback]').hidden = true;
        restore();
        return () => { listeners.abort(); observer?.disconnect(); };
    }

    function syncGraph() {
        const root = document.querySelector('[data-franchise-graph]');
        if (root === mountedRoot) return;
        cleanup?.();
        mountedRoot = root;
        cleanup = root && mount(root);
    }
    window.ryokanRegisterPageInit('franchise-graph', {
        check() { syncGraph(); return Boolean(mountedRoot); },
    });
})();
