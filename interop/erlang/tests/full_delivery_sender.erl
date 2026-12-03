%% SPDX-License-Identifier: AGPL-3.0-only
-module(full_delivery_sender).
-export([run/2]).

run(Endpoint,Dir) ->
    Peer = <<"rust.test">>,
    Key = <<"bin:u:Echo">>,
    %% Prefix 4, header 28, path 4, key 10, trace 25, one payload byte.
    {ok,Edge} = parrot_delivery:open(Endpoint,Peer,3,72),
    try
        parrot_trace:scope(<<1,1:128,2:64>>,tell,fun() ->
            Send = fun(Payload) ->
                parrot_delivery:deliver_with_ack(Edge,<<"/",16#5355/utf8>>,Key,Payload,5000)
            end,
            {error,overloaded} = Send(<<7,8>>),
            {error,{remote,13,_}} = Send(<<7>>),
            0 = parrot_delivery:pending_bytes(Edge),
            {error,{remote,13,_}} = Send(<<7>>)
        end)
    after parrot_delivery:close(Edge) end,
    Seconds = list_to_integer(os:getenv("PARROT_ERLANG_FULL_SECONDS","0")),
    true = Seconds >= 0 andalso Seconds =< 3600,
    Path = <<"/user/ledger">>,
    Size = 1048576 - 28 - byte_size(Path) - byte_size(Key),
    Tails = [{Lane,binary:copy(<<(Lane+1)>>,Size-5)} || Lane <- lists:seq(0,7)],
    Limit = 8 * (1048576 + 4),
    {ok,S} = parrot_delivery:open(Endpoint,Peer,9,Limit),
    try
        Start = erlang:monotonic_time(millisecond),
        Loop = fun Again(Round,NextSample) ->
            Caller = self(),
            Batch = make_ref(),
            [spawn_link(fun() ->
                Result = parrot_delivery:deliver_with_ack(S,Path,Key,<<Round:32/little,Lane,Tail/binary>>,10000),
                Caller ! {Batch,Lane,Result}
            end) || {Lane,Tail} <- Tails],
            case Round of
                0 ->
                    await_gate(filename:join(Dir,"entered-full"),Start+8000),
                    await_full(S,Start+8000),
                    Limit = parrot_delivery:pending_bytes(S),
                    {error,overloaded} = parrot_delivery:deliver_with_ack(S,Path,Key,<<99>>,5000),
                    ok = file:write_file(filename:join(Dir,"release-full"),<<>>);
                _ -> ok
            end,
            [receive {Batch,Lane,Result} -> ok = Result after 10000 -> error(missing_receipt) end
             || {Lane,_} <- Tails],
            0 = parrot_delivery:pending_count(S),
            0 = parrot_delivery:pending_bytes(S),
            Elapsed = erlang:monotonic_time(millisecond)-Start,
            Count = Round+1,
            Finished = Count >= 2 andalso Elapsed >= Seconds*1000,
            Next = case Elapsed >= NextSample orelse Finished of
                true -> sample(Count,Elapsed), Elapsed+5000;
                false -> NextSample
            end,
            case Finished of
                true -> io:format("ERLANG-FULL-PASS ~s~n",[json:encode(#{rounds=>Count,lanes=>8,
                    body_bytes=>1048576,payload_bytes=>Size,elapsed_ms=>Elapsed})]);
                false -> Again(Count,Next)
            end
        end,
        Loop(0,0)
    after parrot_delivery:close(S) end.

await_gate(Path,Deadline) ->
    case filelib:is_file(Path) of
        true -> ok;
        false -> true = erlang:monotonic_time(millisecond) < Deadline,
                 timer:sleep(5), await_gate(Path,Deadline)
    end.
await_full(S,Deadline) ->
    case parrot_delivery:pending_count(S) of
        8 -> ok;
        _ -> true = erlang:monotonic_time(millisecond) < Deadline,
             timer:sleep(5), await_full(S,Deadline)
    end.

sample(Count,Elapsed) ->
    case os:type() of
        {unix,linux} ->
            io:format("ERLANG-FULL-SAMPLE rounds=~p elapsed_ms=~p erlang_rss_kib=~p rust_rss_kib=~p~n",
                      [Count,Elapsed,rss(os:getpid()),rss(os:getenv("PARROT_LEDGER_PID"))]);
        _ -> ok
    end.
rss(Pid) ->
    {ok,Status} = file:read_file(filename:join(["/proc",Pid,"status"])),
    {match,[Value]} = re:run(Status,<<"VmRSS:\\s+(\\d+)">>,[{capture,[1],binary}]),
    binary_to_integer(Value).
