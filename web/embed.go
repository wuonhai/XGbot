package web

import "embed"

//go:generate node scripts/gen_brotli.mjs

// FS embeds all production static assets for the XGbot Web UI (excluding *.test.mjs).
//
//go:embed index.html widget-sandbox.html mark.svg style.css app.mjs hitl.mjs settings.mjs workspace.mjs dom.mjs events.mjs timeline.mjs tools.mjs view.mjs
//go:embed ui/openblocks_adapter.mjs ui/openblocks_export.mjs ui/openblocks_pool.mjs ui/advanced_widget.mjs ui/state.mjs
//go:embed vendor/openblocks/web.mjs vendor/openblocks/core.mjs vendor/openblocks/worker.js vendor/openblocks/worker.js.br
//go:embed vendor/openblocks/chunks/*.js vendor/openblocks/chunks/*.js.br
var FS embed.FS
