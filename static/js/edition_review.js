// Both files use the same timeline. Only the visible pair and at most
// one section ahead per file are decoded. No file paths leave the server.
(() => {
    const clock = seconds => {
        const s = Math.floor(seconds);
        return Math.floor(s / 60) + ':' + String(s % 60).padStart(2, '0');
    };
    class StaleReview extends Error {}
    class PreviewBusy extends Error {}
    async function media(url, type, signal) {
        const response = await fetch(url, { signal, redirect: 'error' });
        if (response.status === 409 || response.status === 404) {
            throw new StaleReview('Review or file changed. Reload this comparison.');
        }
        if (response.status === 503) throw new PreviewBusy('Preview busy. Please retry.');
        if (!response.ok || response.headers.get('Content-Type') !== type) {
            throw new Error('Preview unavailable. Retry or select another track.');
        }
        return response.blob();
    }

    // Both windowed and sidecar cues use absolute episode timestamps.
    // Never insert subtitle text as HTML.
    async function parseCues(blob, signal) {
        const loader = document.createElement('video');
        const track = document.createElement('track');
        track.src = URL.createObjectURL(blob);
        try {
            await ready(track, 'load', signal, () => {
                loader.append(track);
                track.track.mode = 'hidden';
            });
            return Array.from(track.track.cues, c => ({start: c.startTime, end: c.endTime, text: c.text}));
        } finally {
            track.remove();
            URL.revokeObjectURL(track.src);
        }
    }

    function ready(element, event, signal, start) {
        return new Promise((resolve, reject) => {
            signal.throwIfAborted();
            const cleanup = new AbortController();
            const options = {signal: cleanup.signal};
            const timer = setTimeout(fail, 15000);
            function finish() {
                clearTimeout(timer);
                cleanup.abort();
            }
            function fail() {
                finish();
                reject(new Error('Preview could not be decoded. Retry or change tracks.'));
            }
            element.addEventListener(event, () => { finish(); resolve(); }, options);
            element.addEventListener('error', fail, options);
            signal.addEventListener('abort', fail, options);
            start();
        });
    }

    function mount(root) {
        const find = selector => root.querySelector(selector);
        const stage = find('.edition-stage');
        if (!stage) return;
        const segment = Number(root.dataset.segment);
        const captionSeconds = Number(root.dataset.captionSeconds);
        // A container may outlast its last frame by a few milliseconds.
        // Never request an empty tail or seek back into the previous segment.
        const endTolerance = 0.05;
        const play = find('[data-play]');
        const seek = find('[data-seek]');
        const align = find('[data-align]');
        const volume = find('[data-volume]');
        const message = find('[data-message]');
        const lifetime = new AbortController();
        const on = (el, event, fn) => el.addEventListener(event, fn, {signal: lifetime.signal});
        const screens = Array.from(root.querySelectorAll('[data-screen]'), (el,index) => {
            const file = find('[data-file="' + el.dataset.screen + '"][data-id="' + el.dataset.id + '"]');
            const video = el.querySelector('video');
            if (index && root.querySelector('[data-candidate]')) {
                el.querySelector('[data-number]').textContent = ' ' + index;
                file.querySelector('[data-candidate-number]').textContent = index;
            }
            return {
                el, file, video, duration: Number(el.dataset.duration), offset: 0,
                listen: el.querySelector('[data-listen]'), overlay: el.querySelector('[data-overlay]'),
                time: el.querySelector('[data-clock]'), captions: video.addTextTrack('subtitles'),
                text: null, loading: null, ahead: null, url: null, key: null
            };
        });
        let pair, audible, length, position = 0, base = 0, frame;
        let playing = false, started = false, seeking = false, pending = null;

        function updateCues(side) {
            const track = side.captions;
            track.mode = 'hidden';
            for (const cue of Array.from(track.cues)) track.removeCue(cue);
            const start = base + side.offset;
            for (const cue of side.text?.cues ?? []) {
                if (cue.end > start && cue.start < start + segment) {
                    track.addCue(new VTTCue(Math.max(0, cue.start - start), cue.end - start, cue.text));
                }
            }
            track.mode = 'showing';
            // Chromium can leave a newly inserted cue at time zero inactive
            // until the first time update when the user is paused.
            if (track.cues.length && side.video.paused && side.video.readyState >= 2 &&
                !side.video.seeking && side.video.currentTime === 0) {
                side.video.currentTime = 0.001;
            }
        }
        function covers(side, range) {
            const start = base + side.offset;
            return range && start >= range.start && start < side.duration &&
                Math.min(start + segment, side.duration) <= range.end + 0.001;
        }
        function cancelCaptions(side) {
            side.loading?.control.abort();
            side.loading = null;
            const status = side.file.querySelector('[data-caption-message]');
            if (status) status.hidden = true;
        }
        function clearCaptions(side) {
            cancelCaptions(side);
            side.text = null;
            updateCues(side);
        }
        async function subtitles(side) {
            const input = side.file.querySelector('[data-subtitle]:checked');
            if (!side.key || side.loading || !input?.value || input.hasAttribute('data-image')) return;
            const start = base + side.offset;
            // Refresh in the final segment so playback can cross the boundary
            // with cues ready. A silent span is valid coverage too.
            const text = side.text;
            if (text && start >= text.start &&
                (text.end >= side.duration || start + segment < text.end - 0.001)) return;
            const external = input.value.startsWith('s');
            const url = endpoint(side);
            url.pathname = url.pathname.replace('/start', '/captions');
            url.searchParams.set('subtitle', input.value);
            if (!external) url.searchParams.set('at', start.toFixed(3));
            const control = new AbortController();
            const range = external ? {start: 0, end: Infinity}
                : {start, end: start + captionSeconds};
            const response = media(url, 'text/vtt', control.signal);
            side.loading = {control, response, ...range};
            const status = side.file.querySelector('[data-caption-message]');
            status.hidden = !!covers(side, text);
            status.textContent = 'Loading subtitles…';
            try {
                const blob = await response;
                const cues = await parseCues(blob, control.signal);
                control.signal.throwIfAborted();
                if (external && !cues.length) throw new Error('No readable subtitle cues. Choose another track.');
                // Keep unusually long cues that began before the new preroll.
                if (text && start >= text.start && start <= text.end) {
                    const alreadyPresent = new Set(cues.map(c => JSON.stringify(c)));
                    for (const old of text.cues) {
                        if (old.start < start && old.end > start &&
                            !alreadyPresent.has(JSON.stringify(old))) cues.push(old);
                    }
                }
                side.text = {...range, cues};
                updateCues(side);
                status.hidden = true;
            } catch (error) {
                if (!control.signal.aborted) {
                    // A failed lookahead can retry at the next boundary.
                    if (!(error instanceof StaleReview) && covers(side, text)) {
                        status.hidden = true;
                        return;
                    }
                    clearCaptions(side);
                    status.hidden = false;
                    status.textContent = 'Subtitles unavailable. ' + error.message;
                    side.file.querySelector('[data-subtitle][value=""]').checked = true;
                }
            } finally {
                if (side.loading?.control === control) side.loading = null;
            }
        }
        function endpoint(side) {
            // The token binds both sides. A candidate switch also changes
            // the current file's review ID and comparison token.
            const url = new URL(pair[1].el.dataset.preview, location.href);
            if (side === pair[0]) url.pathname = url.pathname.replace('/candidate/', '/current/');
            return url;
        }
        function urlFor(side, start) {
            const url = endpoint(side);
            url.searchParams.set('at', (start + side.offset).toFixed(3));
            url.searchParams.set('seconds', segment);
            const audio = side.file.querySelector('[data-audio]:checked');
            const image = side.file.querySelector('[data-image]:checked');
            if (audio) url.searchParams.set('audio', audio.value);
            if (image) url.searchParams.set('subtitle', image.value);
            return url.href;
        }
        function clearAhead(side) {
            side.ahead?.control.abort();
            side.ahead = null;
        }
        function release(side) {
            side.video.pause();
            side.video.removeAttribute('src');
            side.video.load();
            if (side.url) URL.revokeObjectURL(side.url);
            side.url = side.key = null;
        }
        function preload(side) {
            const next = base + segment;
            if (next >= length - endTolerance || next + side.offset >= side.duration - endTolerance) return;
            const key = urlFor(side, next);
            if (side.ahead?.key === key) return;
            clearAhead(side);
            const control = new AbortController();
            const data = media(key, 'video/mp4', control.signal).catch(() => null);
            side.ahead = {key, control, data};
        }
        async function visibleClip(key, signal) {
            // Both FFmpeg slots may still be reading captions across a
            // boundary. Retry a busy clip once when those reads finish.
            const reads = pair.filter(s => s.loading).map(s => s.loading.response);
            try {
                return await media(key, 'video/mp4', signal);
            } catch (error) {
                if (!(error instanceof PreviewBusy) || !reads.length) throw error;
                await Promise.allSettled(reads);
                signal.throwIfAborted();
                return media(key, 'video/mp4', signal);
            }
        }
        async function prepare(side, signal) {
            const {video, overlay} = side;
            if (!side.duration || position + side.offset >= side.duration ||
                (base > 0 && base + side.offset >= side.duration - endTolerance)) {
                clearAhead(side);
                release(side);
                overlay.hidden = false;
                overlay.textContent = side.duration ? 'End of file' : 'Preview unavailable';
                return;
            }
            const key = urlFor(side, base);
            if (key !== side.key) {
                overlay.hidden = false;
                overlay.textContent = 'Preparing…';
                const ahead = side.ahead;
                if (ahead?.key !== key) clearAhead(side);
                let blob = ahead?.key === key ? await ahead.data : null;
                signal.throwIfAborted();
                side.ahead = null;
                if (!blob) blob = await visibleClip(key, signal);
                signal.throwIfAborted();
                release(side);
                side.url = URL.createObjectURL(blob);
                await ready(video, 'loadeddata', signal, () => { video.src = side.url; });
                signal.throwIfAborted();
                side.key = key;
            }
            const target = Math.min(position - base, Math.max(0, video.duration - 0.04));
            if (Math.abs(video.currentTime - target) > 0.015 || video.seeking) {
                await ready(video, 'seeked', signal, () => { video.currentTime = target; });
            }
            signal.throwIfAborted();
            updateCues(side);
            overlay.hidden = true;
        }

        function listen(side) {
            audible = side;
            for (const s of pair) {
                const selected = audible === s && !s.listen.disabled;
                s.video.muted = !selected || Number(volume.value) === 0;
                s.video.volume = Number(volume.value);
                s.listen.setAttribute('aria-pressed', String(selected));
                s.listen.querySelector('span').textContent = selected ? 'Listening' : 'Listen';
            }
        }
        function display(seconds) {
            seek.value = seconds;
            seek.setAttribute('aria-valuetext', clock(seconds) + ' of ' + clock(length));
            find('[data-position]').textContent = clock(seconds);
            for (const s of pair) s.time.textContent = clock(Math.min(s.duration, seconds + s.offset));
        }
        function setPlaying(value) {
            playing = value;
            play.querySelector('span').textContent = playing ? 'Pause' : 'Play';
            play.querySelector('path').setAttribute('d', playing ? 'M3 1h4v14H3ZM10 1h4v14h-4Z' : 'M3 1L15 8L3 15Z');
        }
        function pauseBoth() {
            cancelAnimationFrame(frame);
            for (const side of pair) side.video.pause();
        }
        function stop() {
            pauseBoth();
            setPlaying(false);
        }
        function tick() {
            if (!playing || pending || seeking) return;
            const live = pair.filter(s => s.key && !s.video.ended);
            if (!live.length || live[0].video.currentTime >= segment) {
                if (base + segment >= length - endTolerance) {
                    stop();
                    position = length;
                    display(position);
                    message.textContent = 'End of comparison.';
                } else {
                    move(base + segment);
                }
                return;
            }
            const lead = live[0].video;
            position = Math.min(base + lead.currentTime, length);
            for (const s of pair) {
                if (s.key && s.video.ended) {
                    s.overlay.hidden = false;
                    s.overlay.textContent = 'End of file';
                } else if (live.includes(s) && s.video !== lead && !s.video.seeking
                    && Math.abs(lead.currentTime - s.video.currentTime) > 0.12) {
                    s.video.currentTime = lead.currentTime;
                }
                if (!s.loading && position >= base + segment / 4) preload(s);
            }
            if (Math.abs(Number(seek.value) - position) >= 0.1) display(position);
            frame = requestAnimationFrame(tick);
        }
        async function move(to) {
            seeking = false;
            pauseBoth();
            pending?.abort();
            pending = new AbortController();
            const {signal} = pending;
            started = true;
            position = Math.max(0, Math.min(to, Math.max(0, length - endTolerance)));
            base = Math.floor(position / segment) * segment;
            // Keep a slow window across clip boundaries. Track and pair
            // changes always clear it, even at the same playback position.
            for (const side of pair) {
                if (side.loading && !covers(side, side.loading)) cancelCaptions(side);
            }
            display(position);
            message.textContent = 'Preparing comparison…';
            try {
                await Promise.all(pair.map(s => prepare(s, signal)));
                signal.throwIfAborted();
                if (playing) {
                    listen(audible);
                    await Promise.all(pair.filter(s => s.key).map(s => s.video.play()));
                    signal.throwIfAborted();
                }
                pending = null;
                // Leave both server slots available for the visible videos
                // before requesting text for either side.
                for (const side of pair) subtitles(side);
                message.textContent = align.checked ? 'Endings aligned. Each clock shows its file time.' : 'Both files follow the same timeline.';
                if (playing) frame = requestAnimationFrame(tick);
            } catch (error) {
                if (signal.aborted) return;
                pending.abort();
                pending = null;
                stop();
                for (const s of pair) {
                    if (!s.overlay.hidden && s.duration) s.overlay.textContent = 'Paused';
                }
                message.textContent = error.name === 'NotAllowedError' ? 'Press Play to continue.' :
                    error.name === 'Error' ? error.message : 'Playback failed. Press Play to retry.';
            }
        }

        function timeline() {
            const durations = pair.map(s => s.duration);
            align.disabled = durations.includes(0) || durations[0] === durations[1];
            if (align.disabled) align.checked = false;
            length = align.checked ? Math.min(...durations) : Math.max(...durations);
            for (const s of pair) s.offset = align.checked ? s.duration - length : 0;
            seek.max = length;
            find('[data-length]').textContent = clock(length);
            stage.hidden = length <= 0;
            display(Math.min(position, length));
        }
        function choose(candidate) {
            if (pair?.[1] === candidate) return;
            if (pair) {
                stop();
                pending?.abort();
                pending = null;
                for (const s of pair) {
                    clearCaptions(s);
                    clearAhead(s);
                    release(s);
                }
            }
            pair = [screens[0], candidate];
            for (const s of screens) {
                s.el.hidden = s.file.hidden = !pair.includes(s);
                const tracks = s.file.querySelector('.edition-tracks');
                if (tracks) tracks.hidden = false;
            }
            for (const btn of root.querySelectorAll('[data-candidate]')) {
                btn.setAttribute('aria-pressed', String(candidate.el.dataset.id === btn.dataset.candidate));
            }
            listen(pair.find(s => !s.listen.disabled));
            timeline();
            if (started && length) move(position);
        }
        for (const side of screens) {
            on(side.listen, 'click', () => listen(side));
            on(side.file, 'change', event => {
                if (event.target.matches('[data-subtitle]')) {
                    clearCaptions(side);
                    const image = event.target.hasAttribute('data-image');
                    if (!image && !side.image) {
                        if (!pending && !seeking && event.target.value) {
                            clearAhead(side);
                            subtitles(side);
                        }
                        return;
                    }
                    side.image = image;
                } else if (event.target.matches('[data-audio]')) {
                    listen(side);
                } else return;
                clearAhead(side);
                if (started) move(position);
            });
        }
        for (const btn of root.querySelectorAll('[data-candidate]')) {
            on(btn, 'click', () => choose(screens.find(s => s.el.dataset.screen === 'candidate' && s.el.dataset.id === btn.dataset.candidate)));
        }
        if (find('.edition-choices')) find('.edition-choices').hidden = false;
        choose(screens[1]);
        on(play, 'click', () => {
            if (playing) {
                stop();
                return;
            }
            setPlaying(true);
            move(position >= length ? 0 : position);
        });
        on(seek, 'input', () => {
            seeking = true;
            pending?.abort();
            pending = null;
            pauseBoth();
            display(Number(seek.value));
        });
        const commitSeek = () => {
            if (seeking) move(Number(seek.value));
        };
        on(seek, 'change', commitSeek);
        on(seek, 'blur', commitSeek);
        on(seek, 'pointercancel', commitSeek);
        on(align, 'change', () => {
            const remaining = length - position;
            timeline();
            if (started) move(length - remaining);
        });
        on(volume, 'input', () => listen(audible));
        for (const button of root.querySelectorAll('[data-skip]')) {
            on(button, 'click', () => move(position + Number(button.dataset.skip)));
        }
        on(find('[data-end]'), 'click', () => {
            align.checked = !align.disabled;
            timeline();
            move(length - 30);
        });
        on(root, 'submit', stop);
        on(window, 'pagehide', stop);
        return () => {
            stop();
            pending?.abort();
            lifetime.abort();
            for (const s of screens) {
                cancelCaptions(s);
                clearAhead(s);
                release(s);
            }
        };
    }

    // A boosted visit can replace one review directly with another.
    const host = document.querySelector('.edition-review');
    if (host) {
        window.ryokanCloseComparison?.();
        window.ryokanCloseComparison = mount(host);
    }
    ryokanRegisterPageInit('episode-edition-review', {
        check: () => !!document.querySelector('.edition-review'),
        unmount() {
            window.ryokanCloseComparison?.();
            delete window.ryokanCloseComparison;
        },
    });
})();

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
