%% SPDX-License-Identifier: AGPL-3.0-only
-module(version_ledger).
-export([parrot_init/1, parrot_service/3]).

parrot_init(_Context) -> {ok, []}.

parrot_service(<<"bin:append">>, <<Value>>, Entries) when Value /= 0 ->
    {reply, {<<"bin:accepted">>, <<Value>>}, [Value | Entries]};
parrot_service(<<"bin:history">>, <<>>, Entries) ->
    {reply, {<<"bin:history">>, list_to_binary(lists:reverse(Entries))}, Entries};
parrot_service(_, _, _) ->
    error({component_codec_error, <<"invalid ledger entry">>}).
