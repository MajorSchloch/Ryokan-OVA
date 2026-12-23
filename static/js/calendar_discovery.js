// Boosted Back re-fetches the page. Store the position on this history
// entry so a new visit with the same filters still starts at the top.
(() => {
    const results = document.getElementById('discovery-results');
    if (!results) return;
    // Keep the form visible without JavaScript and on wide screens.
    const toggle = document.querySelector('.discovery-filter-toggle');
    if (toggle) {
        toggle.hidden = false;
        toggle.addEventListener('click', () => {
            toggle.setAttribute('aria-expanded', String(toggle.getAttribute('aria-expanded') !== 'true'));
        });
    }

    results.addEventListener('click', event => {
        const link = event.target.closest('.discovery-card a');
        if (!link || event.button || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
        const card = link.closest('.discovery-card');
        const position = { id: card.id, top: card.getBoundingClientRect().top, y: scrollY };
        history.replaceState({ ...history.state, premierePosition: position }, '');
    }, true);

    const previous = history.state?.premierePosition;
    if (previous) {
        requestAnimationFrame(() => requestAnimationFrame(() => {
            if (!results.isConnected) return;
            const card = document.getElementById(previous.id);
            if (card) scrollBy(0, card.getBoundingClientRect().top - previous.top);
            else scrollTo(0, previous.y);
        }));
    }
})();
