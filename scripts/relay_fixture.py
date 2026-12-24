"""Shared setup for isolated relay acceptance servers."""


def disable_automatic_probes(operations, post):
    """Keep account startup from sending extra inference requests during a test."""
    trace = operations["modelTrace"]
    if trace["schedule"]["enabled"]:
        post("/api/settings/model-trace", {
            "revision": operations["revision"],
            "autoUpdate": trace["autoUpdate"],
            "schedule": {**trace["schedule"], "enabled": False},
        })
