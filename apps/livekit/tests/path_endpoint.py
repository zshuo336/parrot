"""RTC endpoint controlled over stdin by the isolated network regression."""
# SPDX-License-Identifier: AGPL-3.0-only
import asyncio
import json
import os
import sys

from livekit import rtc
from run_media import require


def emit(**values):
    print(json.dumps(values), flush=True)


async def command():
    return (await asyncio.to_thread(sys.stdin.readline)).strip()


async def ssrc(track, field):
    streams = [getattr(s, field).stream.ssrc for s in await track.get_stats() if s.HasField(field)
               and getattr(s, field).stream.kind == 'video']
    require(len(streams) == 1 and streams[0], f'expected one video SSRC, got {streams}')
    return streams[0]


async def camera(room):
    source = rtc.VideoSource(160, 120)
    track = rtc.LocalVideoTrack.create_video_track('camera', source)
    pub = await room.local_participant.publish_track(track, rtc.TrackPublishOptions(
        simulcast=False, source=rtc.TrackSource.SOURCE_CAMERA))
    emit(sid=pub.sid)
    for channel in (0, 1):
        require(await command() == str(channel), 'wrong camera phase')
        rgba = bytes([255 if i in (channel, 3) else 0 for i in range(4)])
        frame = rtc.VideoFrame(160, 120, rtc.VideoBufferType.RGBA, rgba*(160*120))
        for _ in range(32):
            source.capture_frame(frame)
            await asyncio.sleep(.05)
        emit(color=channel, ssrc=await ssrc(track, 'outbound_rtp'))
    require(await command() == 'end', 'missing stop')


async def viewer(arrivals):
    emit(ready=True)
    track, sid, publisher = await asyncio.wait_for(arrivals.get(), 45)
    require(publisher == 'camera', 'unexpected publisher')
    stream = rtc.VideoStream(track, capacity=1, format=rtc.VideoBufferType.RGBA)
    try:
        for channel in (0, 1):
            async with asyncio.timeout(12):
                async for event in stream:
                    frame = event.frame
                    offset = ((frame.height//2)*frame.width+frame.width//2)*4
                    rgb = list(frame.data[offset:offset+3])
                    if rgb[channel] > 180 and all(rgb[i] < 80 for i in range(3) if i != channel):
                        require((frame.width, frame.height) == (160,120), 'wrong frame dimensions')
                        emit(sid=sid, rgb=rgb, ssrc=await ssrc(track, 'inbound_rtp'))
                        break
                else:
                    raise AssertionError('stream ended before phase completed')
        require(await command() == 'end', 'missing stop')
    finally:
        await stream.aclose()


async def main(role):
    room = rtc.Room()
    arrivals = asyncio.Queue()
    room.on('track_subscribed', lambda track, pub, peer: arrivals.put_nowait((track, pub.sid, peer.identity)))
    await room.connect(os.environ['LIVEKIT_URL'], os.environ['RTC_TEST_TOKEN'], rtc.RoomOptions(auto_subscribe=False))
    try:
        if role == 'camera':
            await camera(room)
        else:
            await viewer(arrivals)
    finally:
        await room.disconnect()


if __name__ == '__main__':
    asyncio.run(main(sys.argv[1]))
