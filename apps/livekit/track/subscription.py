"""LiveKit RoomService subscription control for one host-provisioned track and viewer."""
# SPDX-License-Identifier: AGPL-3.0-only
import asyncio
import json
import secrets
import re

from livekit import api
from parrot_protocol.ray_gw import ParrotDispatcher
from parrot_protocol import wire
from parrot_protocol.loopback_client import exchange


async def permitted(policy, viewer_sid, track_sid):
    query = json.dumps(dict(viewer_sid=viewer_sid, track_sid=track_sid)).encode()
    cid = secrets.randbits(32)
    request = wire.Frame(wire.FT_ASK, cid, policy['path'], 'bin:livekit/CheckSubscription',
                         wire.with_reply_to_prefix('/reply', query))
    reply = await exchange(policy['port'], request, node_id='livekit-query-' + secrets.token_hex(12))
    if (reply.ft != wire.FT_REPLY or reply.type_key != 'bin:livekit/SubscriptionDecision' or
            reply.payload not in (b'\x00', b'\x01')):
        raise RuntimeError('room policy did not return a decision')
    return reply.payload == b'\x01'


def parrot_entry(ctx):
    binding = json.loads(ctx['config'])
    fields = {'room', 'publisher', 'track_sid', 'subscriber'}
    if not isinstance(binding, dict) or set(binding) not in (fields, fields | {'policy'}) or not all(
            isinstance(binding[key], str) and 0 < len(binding[key].encode()) <= 256 for key in fields):
        raise ValueError('expected room, publisher, track_sid and subscriber in deployment config')
    policy = binding.get('policy')
    if 'policy' in binding and not (isinstance(policy, dict) and set(policy) == {'port','path'} and
            type(policy['port']) is int and 0 < policy['port'] <= 65535 and isinstance(policy['path'], str) and
            re.fullmatch(r'/user/lk-policy-[0-9a-f]{32}', policy['path'])):
        raise ValueError('invalid room policy endpoint')

    async def update(subscribe):
        async with api.LiveKitAPI() as client:
            if subscribe:
                viewer = await client.room.get_participant(api.RoomParticipantIdentity(
                    room=binding['room'], identity=binding['subscriber']))
                if not viewer.permission.can_subscribe:
                    return b'denied'
            publisher = await client.room.get_participant(api.RoomParticipantIdentity(
                room=binding['room'], identity=binding['publisher']))
            if not any(track.sid == binding['track_sid'] for track in publisher.tracks):
                return b'track-unavailable'
            if subscribe and policy is not None and not await permitted(policy, viewer.sid, binding['track_sid']):
                return b'denied'
            await client.room.update_subscriptions(api.UpdateSubscriptionsRequest(
                room=binding['room'], identity=binding['subscriber'],
                track_sids=[binding['track_sid']], subscribe=subscribe))
            return b'accepted'

    dispatcher = ParrotDispatcher()

    @dispatcher.handler('bin:livekit/SetSubscribed')
    def set_subscribed(_key, payload):
        if payload not in (b'\x00', b'\x01'):
            raise ValueError('SetSubscribed requires one byte, zero or one')
        receipt = asyncio.run(asyncio.wait_for(update(payload == b'\x01'), timeout=8))
        return 'bin:livekit/SubscriptionResult', receipt

    return dispatcher
