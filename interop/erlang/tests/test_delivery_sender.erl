%% SPDX-License-Identifier: AGPL-3.0-only
-module(test_delivery_sender).
-export([run/0]).

run() ->
    try
        [Port,Dir] = init:get_plain_arguments(),
        {ok,S} = parrot_delivery:open("127.0.0.1:"++Port, <<"rust.test">>, 1),
        Key = <<"bin:u:Echo">>, Path = <<"/user/ledger">>,
        Add = fun(N,T) -> parrot_delivery:deliver_with_ack(S,Path,Key,<<N>>,T) end,
        ok = Add(7,5000),
        {error,{remote,13,_}} = parrot_delivery:deliver_with_ack(S,<<"/user/other">>,Key,<<99>>,5000),
        {error,{remote,6,_}} = parrot_delivery:deliver_with_ack(S,Path,<<"bin:unknown">>,<<99>>,5000),
        Oversize = 1048576 - 28 - byte_size(Path) - byte_size(Key) + 1,
        {error,frame_too_large} = parrot_delivery:deliver_with_ack(S,Path,Key,binary:copy(<<0>>,Oversize),5000),
        {error,invalid_message} = parrot_delivery:deliver_with_ack(S,Path,<<255>>,<<>>,5000),
        {error,invalid_message} = parrot_delivery:deliver_with_ack(S,Path,<<"parrot:durable#v1">>,<<>>,5000),
        First = spawn(fun() -> exit(Add(11,5000)) end),
        Mon = monitor(process,First),
        entered(Dir,11),
        1 = parrot_delivery:pending_count(S),
        55 = parrot_delivery:pending_bytes(S),
        {error,overloaded} = Add(99,5000),
        exit(First,kill),
        receive {'DOWN',Mon,process,First,killed} -> ok end,
        until(fun() -> parrot_delivery:pending_count(S) =:= 0 end),
        0 = parrot_delivery:pending_bytes(S),
        Parent = self(),
        spawn(fun() -> Parent ! {second,Add(3,5000)} end),
        until(fun() -> parrot_delivery:pending_count(S) =:= 1 end),
        release(Dir,11),
        entered(Dir,3),
        receive {second,Early} -> error({late_receipt_completed_next_request,Early}) after 200 -> ok end,
        release(Dir,3),
        receive {second,ok} -> ok after 5000 -> error(missing_completion) end,
        spawn(fun() -> Parent ! {slow,Add(5,1000)} end),
        entered(Dir,5),
        receive {slow,{error,timeout}} -> ok after 2000 -> error(missing_timeout) end,
        until(fun() -> parrot_delivery:pending_count(S) =:= 0 end),
        0 = parrot_delivery:pending_bytes(S),
        release(Dir,5),
        ok = Add(2,5000),
        spawn(fun() -> Parent ! {closing,Add(9,5000)} end),
        entered(Dir,9),
        ok = parrot_delivery:close(S),
        receive {closing,{error,closed}} -> ok after 1000 -> error(waiter_survived_close) end,
        {error,closed} = Add(99,5000),
        ok = parrot_delivery:close(S),
        release(Dir,9),
        {ok,Fresh} = parrot_delivery:open("127.0.0.1:"++Port, <<"rust.test">>, 1),
        ok = parrot_delivery:deliver_with_ack(Fresh,Path,Key,<<4>>,5000),
        ok = parrot_delivery:close(Fresh),
        ok = full_delivery_sender:run("127.0.0.1:"++Port,Dir),
        halt(0)
    catch C:R:Stack -> io:format(standard_error,"~p:~p ~p~n",[C,R,Stack]), halt(1) end.

entered(Dir,N) -> until(fun() -> filelib:is_file(filename:join(Dir,"entered-"++integer_to_list(N))) end).
release(Dir,N) -> ok = file:write_file(filename:join(Dir,"release-"++integer_to_list(N)),<<>>).
until(Check) -> until(Check,erlang:monotonic_time(millisecond)+4000).
until(Check,Deadline) ->
    case Check() of
        true -> ok;
        false -> true = erlang:monotonic_time(millisecond) < Deadline, timer:sleep(5), until(Check,Deadline)
    end.
