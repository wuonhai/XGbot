package web

import "embed"

// FS embeds all production static assets for the XGbot Web UI (excluding *.test.mjs).
//
//go:embed index.html mark.svg style.css app.mjs demo.mjs dom.mjs events.mjs timeline.mjs tools.mjs view.mjs
//go:embed ui/actions.mjs ui/eval.mjs ui/parser.mjs ui/registry.mjs ui/renderer.mjs ui/state.mjs
//go:embed ui/components/*.mjs
var FS embed.FS
