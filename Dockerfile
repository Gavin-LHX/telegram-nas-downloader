FROM python:3.12-slim

ENV PYTHONUNBUFFERED=1
ENV MALLOC_ARENA_MAX=2

WORKDIR /app

COPY pyproject.toml README.md /app/
COPY src /app/src

RUN pip install --no-cache-dir .

ENV PYTHONDONTWRITEBYTECODE=1

VOLUME ["/data", "/downloads"]

EXPOSE 8080

CMD ["telegram-nas", "-c", "/data/config.yaml", "web"]
