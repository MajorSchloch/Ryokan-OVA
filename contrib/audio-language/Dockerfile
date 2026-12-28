# Build an optional read-only directory, not another running service.
FROM python:3.13-slim-trixie@sha256:8ecf205d1da0963036b80808e1d91b2a92c6eb305ecf9e663b5b4934e33d0f1f AS dependencies
COPY requirements.txt /tmp/audio-requirements.txt
RUN python -m pip install --no-cache-dir --no-compile --only-binary=:all: --require-hashes \
    --target /bundle/linux -r /tmp/audio-requirements.txt

# Only this build step needs network access to the model repository.
COPY model.sha256 /tmp/model.sha256
RUN python -c "import pathlib,urllib.request; p=pathlib.Path('/bundle/model'); p.mkdir(); [urllib.request.urlretrieve('https://huggingface.co/Systran/faster-whisper-base/resolve/ebe41f70d5b6dfa9166e2c581c45c9c0cfc57b66/'+name, p/name) for name in ('config.json','model.bin','tokenizer.json','vocabulary.txt')]" \
    && cd /bundle/model && sha256sum -c /tmp/model.sha256

FROM scratch
COPY --from=dependencies /bundle /
