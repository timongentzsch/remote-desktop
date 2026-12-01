"""`bridge.py relay HOST` relays port 8765 to HOST's, as a proxy or tunnel does: it takes whatever the host sends
at once and passes it on as fast as its own way out allows (rate-test.sh)."""
import asyncio, sys


async def pipe(reader, writer):
    try:
        while data := await reader.read(65536):
            writer.write(data)
            await writer.drain()
    except (ConnectionError, asyncio.CancelledError):
        pass
    finally:
        writer.close()


async def join(a, b):
    await asyncio.gather(pipe(a[0], b[1]), pipe(b[0], a[1]))


async def relay(host):
    async def client(reader, writer):
        await join((reader, writer), await asyncio.open_connection(host, 8765))

    await asyncio.start_server(client, "0.0.0.0", 8765, limit=1 << 20)
    await asyncio.Event().wait()


asyncio.run(relay(sys.argv[2]))
