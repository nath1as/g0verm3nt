"""Which shipping zone a country belongs to."""

ZONES = {
    "US": "domestic",
    "DE": "europe", "FR": "europe", "ES": "europe", "IT": "europe", "NL": "europe", "SE": "europe",
    "GL": "remote", "SJ": "remote", "FK": "remote",
}


def zone_for(country: str) -> str:
    """The zone of an ISO country code (case-insensitive); unknown countries are `world`."""
    return ZONES.get(country.upper(), "world")
