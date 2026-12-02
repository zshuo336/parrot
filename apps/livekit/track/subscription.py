"""LiveKit RoomService subscription control for one host-provisioned track and viewer."""
# SPDX-License-Identifier: AGPL-3.0-only
import asyncio
import json

from livekit import api
from parrot_protocol.ray_gw import ParrotDispatcher


def parrot_entry(ctx):
    binding = json.loads(ctx['config'])
    fields = {'room', 'publisher', 'track_sid', 'subscriber'}
    if not isinstance(binding, dict) or set(binding) != fields or not all(
            isinstance(value, str) and 0 < len(value.encode()) <= 256 for value in binding.values()):
        raise ValueError('expected room, publisher, track_sid and subscriber in deployment config')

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
