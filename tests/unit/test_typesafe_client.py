from agent_memory_lib.typesafe_client import TypeSafeClient


def test_client_disabled_without_key():
    assert TypeSafeClient(api_key="").available() is False
    assert TypeSafeClient(api_key="k").available() is True
