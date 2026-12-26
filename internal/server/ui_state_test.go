package server

import (
	"reflect"
	"testing"
)

func TestUIStatePersistenceAndConflict(t *testing.T) {
	state, ts, _ := newTestServer(t, nil)
	create := func() string {
		res := timelineAPI(t, "POST", ts.URL+"/sessions", map[string]bool{"enableUi": true}, "", 201)
		return "/sessions/" + res["id"].(string)
	}
	path, other := create(), create()
	scope := "1:1:1:openblocks"
	patch := func(expected, next map[string]any, status int) {
		t.Helper()
		timelineAPI(t, "PUT", ts.URL+path+"/ui-state", map[string]any{
			"scopeKey": scope, "expected": expected, "state": next,
		}, "", status)
	}
	patch(map[string]any{}, map[string]any{"price": 260}, 200)
	patch(map[string]any{}, map[string]any{"price": 260}, 200) // Lost response.
	patch(map[string]any{}, map[string]any{"promo": false}, 200)
	patch(map[string]any{"price": 160}, map[string]any{"price": 280, "seats": 9}, 409)
	patch(map[string]any{"price": 260}, map[string]any{"price": 250}, 200)

	_, ts = reopenTestServer(t, state, ts, nil)
	want := map[string]any{scope: map[string]any{"price": 250.0, "promo": false}}
	got := timelineAPI(t, "GET", ts.URL+path, nil, "", 200)
	if !reflect.DeepEqual(got["uiState"], want) || len(got["messages"].([]any)) != 0 {
		t.Fatalf("session after restart: %+v", got)
	}
	if got := timelineAPI(t, "GET", ts.URL+path+"/ui-state", nil, "", 200); !reflect.DeepEqual(got, want) {
		t.Fatalf("state after restart: %+v", got)
	}
	if got := timelineAPI(t, "GET", ts.URL+other+"/ui-state", nil, "", 200); len(got) != 0 {
		t.Fatalf("state leaked across sessions: %+v", got)
	}
	timelineAPI(t, "DELETE", ts.URL+path+"/ui-state", nil, "", 200)
	if got := timelineAPI(t, "GET", ts.URL+path+"/ui-state", nil, "", 200); len(got) != 0 {
		t.Fatalf("state not reset: %+v", got)
	}
	patch(map[string]any{}, map[string]any{"seats": 7}, 200)
	timelineAPI(t, "DELETE", ts.URL+path, nil, "", 200)
	patch(map[string]any{}, map[string]any{"price": 190}, 404)
}

func TestUIStateRejectsInvalidUpdates(t *testing.T) {
	_, ts, _ := newTestServer(t, nil)
	for _, enabled := range []bool{true, false} {
		res := timelineAPI(t, "POST", ts.URL+"/sessions", map[string]bool{"enableUi": enabled}, "", 201)
		url := ts.URL + "/sessions/" + res["id"].(string) + "/ui-state"
		scope := "1:1:1:openblocks"
		for _, req := range []map[string]any{
			{"scopeKey": scope, "state": map[string]int{"v": 1}},
			{"scopeKey": "bad", "expected": map[string]int{}, "state": map[string]int{"v": 1}},
			{"scopeKey": scope, "expected": map[string]int{}, "state": map[string]int{"__proto__": 1}},
			{"scopeKey": scope, "expected": map[string]int{}, "state": map[string]string{"v": "private text"}},
		} {
			timelineAPI(t, "PUT", url, req, "", 400)
		}
		if !enabled {
			timelineAPI(t, "PUT", url, map[string]any{
				"scopeKey": scope, "expected": map[string]int{}, "state": map[string]int{"v": 1},
			}, "", 400)
		}
	}
}
