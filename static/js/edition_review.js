// Explicit playback downloads one bounded preview. Native controls seek
// the local blob, so a browser does not request another server encode.
ryokanRegisterPageInit('episode-edition-review', (() => {
    let root;
    let page;

    async function load(event) {
        const button = event.target.closest('button[data-edition-sample]');
        if (!button) return;
        const player = button.closest('.edition-player');
        const video = player.querySelector('video');
        const status = player.querySelector('[role=status]');
        const buttons = player.querySelectorAll('button');
        if (video.dataset.sample === button.dataset.editionSample) {
            video.play().catch(() => video.focus());
            return;
        }
        buttons.forEach(item => item.disabled = true);
        status.hidden = false;
        status.textContent = 'Preparing preview…';
        const signal = page.signal;
        try {
            const response = await fetch(button.dataset.editionSample, {signal});
            if (response.status === 409) {
                status.textContent = 'A file changed. Reload this comparison before trying again.';
                return;
            }
            if (!response.ok || response.headers.get('Content-Type') !== 'video/mp4') {
                throw new Error('Preview unavailable');
            }
            const clip = await response.blob();
            if (signal.aborted) return;
            if (video.src) URL.revokeObjectURL(video.src);
            video.src = URL.createObjectURL(clip);
            video.dataset.sample = button.dataset.editionSample;
            video.hidden = false;
            status.textContent = 'Preview ready.';
            video.play().catch(() => video.focus());
        } catch (error) {
            if (!signal.aborted) {
                status.textContent = 'Preview unavailable. The file details are still available.';
            }
        } finally {
            buttons.forEach(item => item.disabled = false);
        }
    }

    return {
        check: () => !!document.querySelector('.edition-comparison'),
        mount() {
            root = document.querySelector('.edition-comparison');
            page = new AbortController();
            root.addEventListener('click', load);
        },
        unmount() {
            page.abort();
            root.removeEventListener('click', load);
            root.querySelectorAll('video[src]').forEach(video => {
                video.pause();
                URL.revokeObjectURL(video.src);
            });
        },
    };
})());

// Native decision forms redirect immediately. Attach the existing progress
// toast on the next page while the owned task applies the decision.
ryokanRegisterPageInit('edition-review-progress', {
    check: () => !!document.querySelector('[data-edition-progress]'),
    mount() {
        const marker = document.querySelector('[data-edition-progress]');
        const progressId = marker.dataset.editionProgress;
        marker.remove();
        const url = new URL(location.href);
        if (url.searchParams.get('job') === progressId) {
            url.searchParams.delete('job');
            history.replaceState(history.state, '', url);
        }
        window.ryokanProgressToast({
            progressId,
            title: 'Review decision queued',
            category: 'system',
        });
    },
    unmount() {},
});
