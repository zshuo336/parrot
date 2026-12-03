%% SPDX-License-Identifier: AGPL-3.0-only
-module(cpp_version_sender).
-export([run/0]).

run() ->
    [Port] = init:get_plain_arguments(),
    {ok, S} = parrot_delivery:open("127.0.0.1:" ++ Port, <<"rust.test">>, 8),
    try
        Send = fun(N) -> parrot_delivery:deliver_with_ack(S, <<"/user/forward">>,
                                <<"bin:u:Echo">>, <<N>>, 5000) end,
        ok = Send(7), ok = Send(3),
        Workers = [spawn_monitor(fun() ->
            lists:foreach(fun(Round) -> ok = Send(Lane * 16 + Round) end, lists:seq(0,3))
        end) || Lane <- lists:seq(0,3)],
        lists:foreach(fun({Pid, Ref}) ->
            receive {'DOWN', Ref, process, Pid, normal} -> ok;
                    {'DOWN', Ref, process, Pid, Reason} -> error({lane_failed,Reason})
            after 10000 -> error(lane_timeout) end
        end, Workers),
        {error,{remote,13,_}} = Send(255),
        0 = parrot_delivery:pending_count(S),
        io:format("ERLANG receipts: accepted=18 rejected=13 pending=0~n")
    after parrot_delivery:close(S) end.
