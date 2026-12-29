"""Verify that cancelling a Python chat stream closes its request before the response headers arrive (issue 685).

The wait for the headers runs in the generated binding, so only a test through the built package can see it.
Task `python:e2e:test` runs it with the generated Python e2e suite, after the package is built.
To run it alone:
    cd e2e/python && uv run --no-sync pytest ../../scripts/tests/test_python_stream_cancel.py -q
"""

import asyncio
import contextlib
import gc

import liter_llm
from liter_llm._internal_bindings import ChatCompletionRequest

# The client's own timeout is far longer than the wait for the close, so only the cancel can end the request in time.
CLIENT_TIMEOUT_SECS = 60
CLOSE_WAIT_SECS = 10
REQUEST = '{"model":"openai/gpt-4","messages":[{"role":"user","content":"hi"}],"stream":true}'


async def _cancel_before_headers() -> None:
    received = asyncio.Event()
    closed = asyncio.Event()

    async def never_answer(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        await reader.readuntil(b"\r\n\r\n")
        received.set()
        with contextlib.suppress(ConnectionError):
            while await reader.read(4096):
                pass
        closed.set()
        writer.close()

    server = await asyncio.start_server(never_answer, "127.0.0.1", 0)
    try:
        port = server.sockets[0].getsockname()[1]
        client = liter_llm.create_client(
            api_key="k",
            base_url=f"http://127.0.0.1:{port}/v1",
            timeout_secs=CLIENT_TIMEOUT_SECS,
            max_retries=0,
        )
        stream = liter_llm.chat_stream(client, ChatCompletionRequest.from_json(REQUEST))
        pending = asyncio.ensure_future(anext(stream))
        await asyncio.wait_for(received.wait(), CLOSE_WAIT_SECS)
        assert not pending.done(), "the stream finished although the server sent nothing"

        pending.cancel()
        with contextlib.suppress(asyncio.CancelledError):
            await pending
        await stream.aclose()
        # The binding ends the request when its iterator is released, so no reference to it may remain.
        del pending, stream
        gc.collect()

        await asyncio.wait_for(closed.wait(), CLOSE_WAIT_SECS)
    finally:
        server.close()


def test_cancel_before_the_response_headers_closes_the_connection() -> None:
    """A cancelled stream closes its connection while the server still holds back the headers."""
    asyncio.run(_cancel_before_headers())
