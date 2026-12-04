FROM python:3.12-slim

WORKDIR /app

# 1 = include the headless Chromium used by the GenAI Hub "browser sign-in"
# mode (adds ~300-400 MB). 0 = ROPC sign-in only.
ARG WITH_AAD_BROWSER=1

COPY requirements.txt requirements-aad-browser.txt ./
RUN pip install --no-cache-dir -r requirements.txt \
    && if [ "$WITH_AAD_BROWSER" = "1" ]; then \
         pip install --no-cache-dir -r requirements-aad-browser.txt \
         && python -m playwright install --with-deps chromium; \
       fi

COPY . .

EXPOSE 8000
CMD ["uvicorn", "app.main:app", "--host", "0.0.0.0", "--port", "8000"]
