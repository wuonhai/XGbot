package web

import "embed"

// FS embeds all production static assets for the XGbot Web UI (excluding *.test.mjs).
//
//go:embed index.html mark.svg style.css app.mjs demo.mjs dom.mjs events.mjs timeline.mjs tools.mjs view.mjs
//go:embed ui/openblocks_adapter.mjs ui/openblocks_pool.mjs ui/state.mjs
//go:embed vendor/openblocks/web.mjs vendor/openblocks/core.mjs vendor/openblocks/worker.js vendor/openblocks/chunks/*.js
var FS embed.FS
