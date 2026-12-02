"""Run inside an isolated Linux network with the real LiveKit server and Ray gateway."""
# SPDX-License-Identifier: AGPL-3.0-only
import argparse
import asyncio
from contextlib import AsyncExitStack, asynccontextmanager, contextmanager, suppress
import json
import os
from pathlib import Path
import re
import secrets
import signal
import socket
import subprocess
import sys
import tempfile

from livekit import api, rtc
from parrot_protocol import admin_v2, wire

ROOT = Path(__file__).resolve().parents[3]


def require(condition, message):
    if not condition:
        raise AssertionError(message)


@contextmanager
def service(command, log, env):
    with log.open('x') as output:
        process = subprocess.Popen(command, env=env, stdout=output, stderr=subprocess.STDOUT)
        try:
            yield process
        finally:
            if process.poll() is None:
                process.send_signal(signal.SIGTERM)
                try:
                    process.wait(timeout=30)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
                    raise


async def ready(process, probe):
    async def check():
        while process.poll() is None:
            result = probe()
            if result:
                return result
            await asyncio.sleep(.1)
        raise RuntimeError(f'service exited during startup: {process.returncode}')
    return await asyncio.wait_for(check(), 45)


async def exchange(port, request):
    reader, writer = await asyncio.open_connection('127.0.0.1', port)
    decoder = wire.FrameDecoder()

    async def receive():
        while True:
            frame = decoder.next_frame()
            if frame is not None:
                return frame
            chunk = await reader.read(65536)
            require(chunk, 'gateway closed before reply')
            decoder.feed(chunk)

    try:
        writer.write(wire.build_frame(wire.FT_HANDSHAKE, 1, '', '', wire.handshake_body('rtc-test')))
        require((await receive()).ft == wire.FT_HANDSHAKE_ACK, 'handshake failed')
        writer.write(request.encode())
        await writer.drain()
        reply = await receive()
        require(reply.cid == request.cid, 'wrong reply correlation')
        return reply
    finally:
        writer.close()
        await writer.wait_closed()


async def admin(port, command):
    frame = wire.Frame(wire.FT_SYSTEM_EVENT, command['req_id'], '/reply', '',
                       admin_v2.encode_admin_cmd_v2(command))
    reply = await asyncio.wait_for(exchange(port, frame), 50)
    require(reply.ft == wire.FT_SYSTEM_EVENT, 'missing admin reply')
    result = admin_v2.decode_admin_reply_v2(reply.payload)
    require(result['req_id'] == command['req_id'], 'wrong admin receipt')
    return result


async def subscription(port, cid, path, value):
    frame = wire.Frame(wire.FT_ASK, cid, path, 'bin:livekit/SetSubscribed',
                       wire.with_reply_to_prefix('/reply', bytes([value])))
    reply = await asyncio.wait_for(exchange(port, frame), 12)
    require(reply.ft == wire.FT_REPLY and reply.type_key == 'bin:livekit/SubscriptionResult',
            f'expected subscription receipt, got {reply.ft} {reply.payload!r}')
    return reply.payload.decode()


async def deploy_observed(port, cid, room, publications):
    pub, peer = await asyncio.wait_for(publications.get(), 10)
    require((pub.name, peer) == ('camera', 'camera'), 'unexpected publication')
    binding = dict(room=room, publisher=peer, subscriber='viewer', track_sid=pub.sid)
    deployment = dict(name='camera-' + pub.sid, version='1.0.0', instances={'kind': 'singleton'},
                      artifact=dict(kind='pymodule', module='subscription',
                                    uri=(ROOT / 'apps/livekit/track').as_uri()),
                      config=json.dumps(binding).encode())
    opened = await admin(port, dict(kind='deploy', req_id=cid, component=deployment))
    paths = opened.get('instances', [])
    require(len(paths) == 1, f'deploy failed: {opened}')
    return pub.sid, paths[0]


@asynccontextmanager
async def color_probe(source, track):
    stream = rtc.VideoStream(track, capacity=1, format=rtc.VideoBufferType.RGBA)

    frames = [rtc.VideoFrame(160, 120, rtc.VideoBufferType.RGBA, pixel * (160 * 120))
              for pixel in (b'\xff\x00\x00\xff', b'\x00\xff\x00\xff', b'\x00\x00\xff\xff')]
    channel = None
    sent = [0, 0, 0]
    decoded = asyncio.Queue()

    async def publish():
        while True:
            if channel is not None:
                source.capture_frame(frames[channel])
                sent[channel] += 1
            await asyncio.sleep(.05)

    async def read_video():
        async for event in stream:
            received = event.frame
            width, height = received.width, received.height
            require(width > 0 and height > 0, 'empty decoded frame')
            offset = ((height // 2) * width + width // 2) * 4
            decoded.put_nowait((width, height, list(received.data[offset:offset + 3])))

    async def observe(expected):
        nonlocal channel
        channel = expected
        while True:
            width, height, rgb = await decoded.get()
            if rgb[expected] > 180 and all(rgb[i] < 80 for i in range(3) if i != expected):
                if expected != 2:
                    require((width, height) == (160, 120), 'wrong color frame dimensions')
                return rgb

    sender = asyncio.create_task(publish())
    receiver = asyncio.create_task(read_video())
    try:
        yield observe, sent
    finally:
        sender.cancel()
        with suppress(asyncio.CancelledError):
            await sender
        receiver.cancel()
        with suppress(asyncio.CancelledError):
            await receiver
        await stream.aclose()


async def exercise(port, room, publisher, viewer, service_api):
    arrivals, departures = asyncio.Queue(), asyncio.Queue()
    publications, withdrawals = asyncio.Queue(), asyncio.Queue()
    viewer.on('track_published', lambda pub, peer: publications.put_nowait((pub, peer.identity)))
    viewer.on('track_unpublished', lambda pub, peer: withdrawals.put_nowait((pub.sid, peer.identity)))
    viewer.on('track_subscribed', lambda track, pub, peer: arrivals.put_nowait((track, pub.sid, peer.identity)))
    viewer.on('track_unsubscribed', lambda track, pub, peer: departures.put_nowait(pub.sid))
    source = rtc.VideoSource(160, 120)
    camera = rtc.LocalVideoTrack.create_video_track('camera', source)
    options = rtc.TrackPublishOptions(source=rtc.TrackSource.SOURCE_CAMERA, simulcast=False)
    publication = await publisher.local_participant.publish_track(camera, options)
    sid, path = await deploy_observed(port, 2, room, publications)
    require(sid == publication.sid, 'consumer discovered a different publication')
    require(arrivals.empty(), 'viewer subscribed without a command')
    require(await subscription(port, 3, path, 1) == 'accepted', 'subscription refused')
    track, received_sid, peer = await asyncio.wait_for(arrivals.get(), 10)
    require((received_sid, peer) == (sid, 'camera'), 'viewer received another track')
    colors = []
    async with color_probe(source, track) as (observe, sent):
        for channel in (0, 1):
            colors.append(await asyncio.wait_for(observe(channel), 12))
        require(await subscription(port, 4, path, 0) == 'accepted', 'unsubscribe refused')
        try:
            await asyncio.wait_for(observe(2), 2)
        except asyncio.TimeoutError:
            require(sent[2] >= 15, 'source stopped during unsubscribe observation')
        else:
            raise AssertionError('viewer decoded blue after unsubscribe')
    unsubscribe_event = not departures.empty()
    await publisher.local_participant.unpublish_track(sid)
    require(await asyncio.wait_for(withdrawals.get(), 10) == (sid, 'camera'),
            'consumer missed withdrawal of the first publication')
    replacement_source = rtc.VideoSource(160, 120)
    replacement = rtc.LocalVideoTrack.create_video_track('camera', replacement_source)
    republished = await publisher.local_participant.publish_track(replacement, options)
    new_sid, new_path = await deploy_observed(port, 5, room, publications)
    require(new_sid == republished.sid and new_sid != sid and new_path != path,
            'same-name publication reused a retired binding')
    stale_subscribe = await subscription(port, 6, path, 1)
    require(stale_subscribe == 'track-unavailable', f'stale subscribe returned {stale_subscribe}')
    require(await subscription(port, 7, new_path, 1) == 'accepted', 'replacement refused')
    new_track, received_sid, peer = await asyncio.wait_for(arrivals.get(), 10)
    require((received_sid, peer) == (new_sid, 'camera'), 'viewer subscribed to the wrong generation')
    stale_cancel = await subscription(port, 8, path, 0)
    require(stale_cancel == 'track-unavailable', f'stale cancel returned {stale_cancel}')
    # Start sending only after the stale command, so a buffered frame cannot pass the check.
    async with color_probe(replacement_source, new_track) as (observe, _):
        replacement_rgb = await asyncio.wait_for(observe(1), 12)
    require(await subscription(port, 9, new_path, 0) == 'accepted', 'replacement unsubscribe refused')
    await service_api.room.update_participant(api.UpdateParticipantRequest(
        room=room, identity='viewer', permission=api.ParticipantPermission(can_subscribe=False)))
    require(await subscription(port, 10, new_path, 1) == 'denied', 'revoked viewer accepted')
    try:
        await asyncio.wait_for(arrivals.get(), 1)
    except asyncio.TimeoutError:
        pass
    else:
        raise AssertionError('revoked viewer received the track')
    for cid, deployed in enumerate((path, new_path), 11):
        stopped = await admin(port, dict(kind='stop', req_id=cid, path_prefix=deployed))
        require(stopped['kind'] == 'stopped', f'stop failed: {stopped}')
    retired = await exchange(port, wire.Frame(wire.FT_ASK, 13, path, 'bin:livekit/SetSubscribed',
                             wire.with_reply_to_prefix('/reply', b'\x01')))
    require(retired.ft == wire.FT_REPLY_ERR and wire.decode_err_payload(retired.payload)[0] == 1,
            'retired component accepted a request')
    return dict(room=room, actor=path, track=sid, decoded_rgb=colors, sent_after_unsubscribe=sent[2],
                decoded_blue=False, unsubscribe_event=unsubscribe_event, revoked='denied', actor_retired=True,
                withdrawn=sid, republished=new_sid, replacement_actor=new_path, replacement_rgb=replacement_rgb,
                stale_subscribe=stale_subscribe, stale_cancel=stale_cancel)


async def run(server, root):
    room = 'media-' + secrets.token_hex(6)
    key, secret = 'rtc-test', secrets.token_hex(32)
    url = 'http://127.0.0.1:7880'
    env = dict(os.environ, LIVEKIT_URL=url, LIVEKIT_API_KEY=key, LIVEKIT_API_SECRET=secret,
               RAY_USAGE_STATS_ENABLED='0', RAY_ADDRESS='local', PYTHONUNBUFFERED='1')
    with tempfile.TemporaryDirectory() as temporary:
        config = Path(temporary) / 'livekit.yaml'
        config.write_text(json.dumps(dict(port=7880, bind_addresses=['127.0.0.1'],
            rtc=dict(node_ip=socket.gethostbyname(socket.gethostname()), use_external_ip=False,
                     tcp_port=7881, udp_port=7882), keys={key: secret})))
        with service([server, '--config', str(config)], root/'sfu.log', env) as sfu:
            await ready(sfu, lambda: 'starting LiveKit server' in (root/'sfu.log').read_text())
            with service([sys.executable, str(ROOT/'tools/parrot-obs/ray_gateway.py'), '0'],
                         root/'gateway.log', env) as gateway:
                match = await ready(gateway, lambda: re.search(r'^RAY_GW_PORT=(\d+)$',
                                    (root/'gateway.log').read_text(), re.M))
                async with api.LiveKitAPI(url, key, secret) as client, AsyncExitStack() as cleanup:
                    await client.room.create_room(api.CreateRoomRequest(name=room))
                    cleanup.push_async_callback(client.room.delete_room, api.DeleteRoomRequest(room=room))
                    sessions = []
                    for identity in ('camera', 'viewer'):
                        token = api.AccessToken(key, secret).with_identity(identity).with_grants(
                            api.VideoGrants(room_join=True, room=room, can_publish=identity=='camera',
                                            can_subscribe=identity=='viewer')).to_jwt()
                        session = rtc.Room()
                        await session.connect('ws://127.0.0.1:7880', token, rtc.RoomOptions(auto_subscribe=False))
                        cleanup.push_async_callback(session.disconnect)
                        sessions.append(session)
                    return await exercise(int(match[1]), room, *sessions, client)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--server', required=True)
    parser.add_argument('--output', required=True, type=Path)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    result = asyncio.run(asyncio.wait_for(run(args.server, args.output), 150))
    (args.output/'result.json').write_text(json.dumps(dict(passed=True, **result), indent=2) + '\n')
