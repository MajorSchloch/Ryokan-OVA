(() => {
    if (window.ryokanFranchiseGraphLoaded) return;
    window.ryokanFranchiseGraphLoaded = true;

    const kinds = new Map([
        ['sequence', 'Sequence'],
        ['spin-off', 'Spin-offs'],
        ['side-story', 'Side stories'],
        ['recap', 'Recaps'],
        ['alternative', 'Alternate versions'],
        ['related', 'Other relations'],
    ]);
    const modes = new Set(['show', 'highlight', 'hide']);
    const svgNamespace = 'http://www.w3.org/2000/svg';
    let active = null;

    function html(tag, className, text) {
        const element = document.createElement(tag);
        if (className) element.className = className;
        if (text) element.textContent = text;
        return element;
    }

    function svg(tag, attributes = {}) {
        const element = document.createElementNS(svgNamespace, tag);
        for (const [key, value] of Object.entries(attributes)) element.setAttribute(key, value);
        return element;
    }

    function readGraph(root) {
        const nodes = new Map();
        for (const { dataset } of root.querySelectorAll('[data-graph-node]')) {
            const id = dataset.graphNode;
            if (!id || !dataset.graphTitle || !dataset.graphUrl) continue;
            nodes.set(id, {
                id,
                title: dataset.graphTitle,
                href: dataset.graphUrl,
                date: dataset.graphDate,
                cover: dataset.graphCover,
                role: dataset.graphRole,
                step: dataset.graphStep ? Number(dataset.graphStep) : NaN,
            });
        }
        const edges = [];
        for (const { dataset } of root.querySelectorAll('[data-graph-edge]')) {
            const { graphFrom: from, graphTo: to, graphKind: kind, graphLabel: label } = dataset;
            if (from === to || !nodes.has(from) || !nodes.has(to) || !kinds.has(kind)) continue;
            edges.push({ from, to, kind, label: label || kinds.get(kind) });
        }
        return { nodes, edges };
    }

    function readFilters() {
        const value = new URLSearchParams(location.search).get('relations') || '';
        const filters = new Map();
        for (const filter of value.split(',')) {
            const [kind, mode] = filter.split(':');
            if (kinds.has(kind) && modes.has(mode) && mode !== 'show') filters.set(kind, mode);
        }
        return filters;
    }

    function filterQuery(filters) {
        return [...kinds.keys()].filter(kind => filters.has(kind))
            .map(kind => `${kind}:${filters.get(kind)}`).join(',');
    }

    function setFilters(url, value) {
        if (value) url.searchParams.set('relations', value);
        else url.searchParams.delete('relations');
        return url;
    }

    function filterNavigation(root, query) {
        for (const link of root.querySelectorAll('a[data-graph-lens-link], a[data-graph-focus-link]')) {
            link.href = setFilters(new URL(link.href), query);
        }
        for (const form of root.querySelectorAll('form[data-graph-focus-form]')) {
            let input = form.querySelector('input[name="relations"]');
            if (!input && query) {
                input = html('input');
                input.type = 'hidden';
                input.name = 'relations';
                form.append(input);
            }
            if (input) {
                input.value = query;
                input.disabled = !query;
            }
        }
    }

    function filterControls(edges, filters) {
        const available = new Set(edges.map(edge => edge.kind));
        const details = html('details', 'franchise-graph-filter');
        details.append(html('summary', '', 'Relation filters'));
        const choices = html('div', 'franchise-graph-filter-grid');
        for (const [kind, name] of kinds) {
            if (!available.has(kind)) continue;
            const row = html('label', 'franchise-graph-filter-row');
            row.dataset.kind = kind;
            const label = html('span', 'franchise-graph-filter-name', name);
            const select = html('select');
            select.dataset.relationFilter = kind;
            for (const mode of modes) {
                const option = html('option', '', mode[0].toUpperCase() + mode.slice(1));
                option.value = mode;
                select.append(option);
            }
            select.value = filters.get(kind) || 'show';
            row.append(label, select);
            choices.append(row);
        }
        details.append(choices);
        return details;
    }

    function makeNode(node, focus, relations, query, showOrder = false) {
        const card = html('a', 'franchise-graph-node');
        card.dataset.releaseId = node.id;
        card.href = setFilters(new URL(node.href, location.href), query);
        card.setAttribute('hx-boost', 'false');
        if (node.id === focus) card.setAttribute('aria-current', 'true');
        if (showOrder && Number.isFinite(node.step)) {
            const step = html('span', 'franchise-graph-step', String(node.step));
            step.setAttribute('aria-hidden', 'true');
            card.append(step, html('span', 'visually-hidden', `Step ${node.step}`));
        }
        if (node.cover) {
            const image = html('img', 'franchise-graph-cover');
            image.src = node.cover;
            image.alt = '';
            image.loading = 'lazy';
            image.width = 28;
            image.height = 42;
            card.append(image);
        }
        const copy = html('span', 'franchise-graph-node-copy');
        copy.append(html('strong', '', node.title));
        if (node.date) copy.append(html('small', 'franchise-graph-date', node.date));
        if (node.role) copy.append(html('span', 'franchise-graph-role', node.role));
        if (relations.length) {
            const tags = html('span', 'franchise-graph-relation-tags');
            const seen = new Set();
            for (const edge of relations) {
                if (seen.has(edge.kind)) continue;
                seen.add(edge.kind);
                const tag = html('small', 'franchise-graph-relation-tag', edge.label);
                tag.dataset.kind = edge.kind;
                tags.append(tag);
            }
            copy.append(tags);
        }
        card.append(copy);
        return card;
    }

    function graphRows({ nodes, edges }, focus, filters, all) {
        const steps = [...nodes.values()].filter(node => Number.isFinite(node.step))
            .sort((a, b) => a.step - b.step);
        if (!steps.length) steps.push(nodes.get(focus));
        const primary = new Map(steps.map((step, index) => [step.id, index]));
        const rows = steps.map(step => ({ step, branches: [] }));
        const visibleEdges = edges.filter(edge => filters.get(edge.kind) !== 'hide');
        const adjacent = new Map();
        for (const edge of visibleEdges) {
            for (const id of [edge.from, edge.to]) {
                if (!adjacent.has(id)) adjacent.set(id, []);
                adjacent.get(id).push(edge);
            }
        }
        const focusAnchor = (adjacent.get(focus) || [])
            .map(edge => edge.from === focus ? edge.to : edge.from)
            .find(id => primary.has(id));
        const anchorStep = primary.get(focus) ?? primary.get(focusAnchor) ?? 0;
        for (const node of nodes.values()) {
            if (primary.has(node.id)) continue;
            const relations = adjacent.get(node.id) || [];
            const neighborIds = relations.map(edge => edge.from === node.id ? edge.to : edge.from);
            const highlighted = relations.some(edge => filters.get(edge.kind) === 'highlight');
            const relatedOptional = node.role === 'Optional' && relations.length > 0;
            if (node.id !== focus && !all && !relatedOptional && !highlighted && !neighborIds.includes(focus)) continue;
            const row = neighborIds.includes(focus) ? anchorStep :
                neighborIds.filter(id => primary.has(id)).map(id => primary.get(id))[0] ?? anchorStep;
            rows[row].branches.push({ node, relations });
        }
        return { rows, visibleEdges, adjacent };
    }

    function positionEdge(start, end, sameLane, index, parallel) {
        if (sameLane) {
            const x = Math.min(start.left, end.left);
            const y1 = start.top + start.height / 2;
            const y2 = end.top + end.height / 2;
            const gutter = Math.max(3, x - 8 - (index % 3) * 3);
            return { d: `M ${start.left} ${y1} H ${gutter} V ${y2} H ${end.left}`, label: null };
        }
        const leftToRight = start.left < end.left;
        const x1 = leftToRight ? start.right : start.left;
        const x2 = leftToRight ? end.left : end.right;
        const y1 = start.top + start.height / 2;
        const y2 = end.top + end.height / 2;
        const middle = (x1 + x2) / 2 + (index % 3 - 1) * 6;
        const bend = Math.ceil(parallel / 2) * (parallel % 2 ? 15 : -15);
        const midY = (y1 + y2) / 2 + bend * 0.75;
        return {
            d: `M ${x1} ${y1} C ${middle} ${y1 + bend} ${middle} ${y2 + bend} ${x2} ${y2}`,
            label: Math.abs(x2 - x1) >= 84 && Math.abs(y2 - y1) < 48 ? { x: middle, y: midY - 5 } : null,
        };
    }

    function paintEdges(chart, svgLayer, cards, edges, filters, focus) {
        const area = chart.getBoundingClientRect();
        if (!area.width || !area.height) return;
        svgLayer.setAttribute('viewBox', `0 0 ${area.width} ${area.height}`);
        const positions = new Map();
        for (const [id, card] of cards) {
            const box = card.getBoundingClientRect();
            positions.set(id, {
                left: box.left - area.left, right: box.right - area.left,
                top: box.top - area.top, bottom: box.bottom - area.top,
                height: box.height, x: box.left - area.left + box.width / 2,
            });
        }
        const painted = [];
        const parallel = new Map();
        for (const [index, edge] of edges.entries()) {
            const start = positions.get(edge.from);
            const end = positions.get(edge.to);
            if (!start || !end) continue;
            const high = filters.get(edge.kind) === 'highlight';
            const current = edge.from === focus || edge.to === focus;
            const group = svg('g', {
                'data-kind': edge.kind,
                class: `franchise-graph-edge${high ? ' is-highlighted' : ''}${current ? ' is-near-focus' : ''}`,
            });
            const pair = [edge.from, edge.to].sort().join(',');
            const offset = parallel.get(pair) || 0;
            parallel.set(pair, offset + 1);
            const sameLane = Math.abs(start.left - end.left) < 2;
            const directSequence = edge.kind === 'sequence' && sameLane && end.top >= start.bottom && end.top - start.bottom < 36;
            const shape = directSequence ? { d: `M ${start.x} ${start.bottom} V ${end.top}`, label: null }
                : positionEdge(start, end, sameLane, index, offset);
            const path = svg('path', { d: shape.d });
            if (edge.kind !== 'alternative' && edge.kind !== 'related') {
                path.setAttribute('marker-end', 'url(#franchise-graph-direction)');
            }
            const title = svg('title');
            title.textContent = edge.label;
            group.append(title, path);
            if (shape.label && (high || current)) {
                const text = svg('text', { ...shape.label, 'text-anchor': 'middle' });
                text.textContent = edge.label;
                group.append(text);
            }
            painted.push({ group, high });
        }
        // Draw highlighted relations above the regular lines at intersections.
        painted.sort((a, b) => Number(a.high) - Number(b.high));
        const defs = svg('defs');
        const arrow = svg('marker', {
            id: 'franchise-graph-direction', viewBox: '0 0 6 6', orient: 'auto',
            markerUnits: 'userSpaceOnUse', markerWidth: 6, markerHeight: 6, refX: 6, refY: 3,
        });
        arrow.append(svg('path', { d: 'M 0 0 L 6 3 L 0 6 Z', fill: 'context-stroke' }));
        defs.append(arrow);
        svgLayer.replaceChildren(defs, ...painted.map(edge => edge.group));
    }

    function mount(root) {
        const canvas = root.querySelector('[data-graph-canvas]');
        if (!canvas) return null;
        const model = readGraph(root);
        const focus = model.nodes.has(root.dataset.graphFocus) ? root.dataset.graphFocus : model.nodes.keys().next().value;
        if (!focus) return null;

        const filters = readFilters();
        const controls = filterControls(model.edges, filters);
        controls.hidden = model.edges.length === 0;
        const toolbar = html('div', 'franchise-graph-tools');
        const scope = html('label', 'franchise-graph-scope');
        const all = html('input');
        all.type = 'checkbox';
        scope.append(all, html('span', '', 'Show all releases'));
        toolbar.append(controls, scope);
        scope.hidden = [...model.nodes.values()].every(node => Number.isFinite(node.step));
        toolbar.hidden = controls.hidden && scope.hidden;
        const chart = html('div', 'franchise-graph-chart');
        const viewport = html('div', 'franchise-graph-viewport');
        viewport.setAttribute('role', 'region');
        viewport.setAttribute('aria-label', 'Franchise graph');
        viewport.tabIndex = 0;
        const wires = svg('svg', { class: 'franchise-graph-wires', 'aria-hidden': 'true' });
        const grid = html('div', 'franchise-graph-rows');
        chart.append(wires, grid);
        viewport.append(chart);
        canvas.replaceChildren(toolbar, viewport);
        canvas.hidden = false;

        let draw = () => {};
        const observer = typeof ResizeObserver === 'function' ? new ResizeObserver(() => draw()) : null;
        const showOrder = ['first-watch', 'story'].includes(root.dataset.graphTimeline);
        const render = () => {
            const query = filterQuery(filters);
            const { rows, visibleEdges, adjacent } = graphRows(model, focus, filters, all.checked);
            const cards = new Map();
            const layout = [];
            let hasBranches = false;
            for (const row of rows) {
                const slot = html('div', 'franchise-graph-row');
                const relations = (adjacent.get(row.step.id) || []).filter(({ from, to, kind }) =>
                    kind !== 'sequence' && row.step.id !== focus && (from === focus || to === focus));
                const node = makeNode(row.step, focus, relations, query, showOrder);
                cards.set(row.step.id, node);
                slot.append(node);
                if (row.branches.length) {
                    hasBranches = true;
                    const branches = html('div', 'franchise-graph-branches');
                    for (const entry of row.branches) {
                        const card = makeNode(entry.node, focus, entry.relations, query);
                        cards.set(entry.node.id, card);
                        branches.append(card);
                    }
                    slot.append(branches);
                }
                layout.push(slot);
            }
            chart.classList.toggle('has-branches', hasBranches);
            grid.replaceChildren(...layout);
            const nearby = new Map();
            for (const edge of visibleEdges) {
                if (!cards.has(edge.from) || !cards.has(edge.to)) continue;
                for (const [id, other] of [[edge.from, edge.to], [edge.to, edge.from]]) {
                    if (!nearby.has(id)) nearby.set(id, []);
                    nearby.get(id).push(`${edge.label}: ${model.nodes.get(other).title}`);
                }
            }
            for (const [id, card] of cards) {
                const connections = nearby.get(id);
                if (connections) card.setAttribute('aria-description', connections.join('. '));
            }
            draw = () => paintEdges(chart, wires, cards, visibleEdges, filters, focus);
            draw();
            filterNavigation(root, query);
        };
        controls.addEventListener('change', event => {
            const { relationFilter: kind } = event.target.dataset;
            if (!kinds.has(kind) || !modes.has(event.target.value)) return;
            const mode = event.target.value;
            if (mode === 'show') filters.delete(kind);
            else filters.set(kind, mode);
            const url = setFilters(new URL(location.href), filterQuery(filters));
            history.replaceState(history.state, '', url);
            render();
        });
        all.addEventListener('change', render);
        observer?.observe(chart);
        render();
        const selected = chart.querySelector('[aria-current="true"]');
        if (selected) {
            const view = viewport.getBoundingClientRect();
            const card = selected.getBoundingClientRect();
            if (card.bottom > view.bottom) viewport.scrollTop = card.top - view.top - view.height / 3;
        }
        for (const fallback of root.querySelectorAll('[data-graph-fallback]')) fallback.hidden = true;
        return observer;
    }

    const root = () => document.querySelector('[data-franchise-graph]');
    window.ryokanRegisterPageInit('franchise-graph', {
        check: () => Boolean(root()),
        mount() { active = mount(root()); },
        unmount() {
            active?.disconnect();
            active = null;
        },
    });
})();
