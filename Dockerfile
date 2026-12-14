FROM python:3.11-slim

WORKDIR /app

ENV PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    MALLOC_ARENA_MAX=2 \
    MALLOC_TRIM_THRESHOLD_=65536 \
    TZ=Asia/Shanghai

COPY pyproject.toml README.md ./
COPY src ./src

RUN pip install --no-cache-dir .

COPY config.yaml config.example.yaml ./

VOLUME ["/app/data"]

EXPOSE 8080

CMD ["tinyrobots", "-c", "/app/config.yaml", "run"]
