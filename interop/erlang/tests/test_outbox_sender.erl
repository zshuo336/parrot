%% SPDX-License-Identifier: AGPL-3.0-only
-module(test_outbox_sender).
-export([run/0]).

run() ->
    try
        [Program,Root,Port,Phase] = init:get_plain_arguments(),
        Open = fun(Dir,Session) ->
            parrot_outbox:open(Program,filename:join(Root,Dir),"reader.test",
                "tcp://rust.test@127.0.0.1:"++Port,"/user/counter",Session,filename:join(Root,"client-tls"))
        end,
        case Phase of "inspect" -> {error,invalid} = Open("wal","different-stream"); _ -> ok end,
        {ok,Box} = Open("wal","ledger"),
        Submit = fun(Id,N) -> parrot_outbox:submit(Box,Id,<<"counter:add">>,<<N>>) end,
        First = fun(Trace,Span) ->
            Parent = <<1,(binary:copy(<<Trace,0>>,8))/binary,(binary:copy(<<Span,0>>,4))/binary>>,
            parrot_trace:scope(Parent,tell,fun() -> Submit(<<"first">>,7) end)
        end,
        case Phase of
            "commit" ->
                {ok,1} = First(7,8),
                {error,timeout} = parrot_outbox:wait_for_commit(Box,1,150),
                {ok,1,0} = parrot_outbox:status(Box),
                {ok,1} = First(17,18),
                Mon = monitor(process,Box),
                [Native] = [P || P <- erlang:ports(), erlang:port_info(P,name) =:= {name,Program}],
                {os_pid,Pid} = erlang:port_info(Native,os_pid),
                ok = file:write_file(filename:join(Root,"native-pid"),integer_to_binary(Pid)),
                ok = file:write_file(filename:join(Root,"pending"),<<>>),
                receive {'DOWN',Mon,process,Box,_} -> ok end,
                {error,closed} = parrot_outbox:status(Box),
                ok = file:write_file(filename:join(Root,"port-gone"),<<>>),
                receive never -> ok end;
            "recover" ->
                case parrot_outbox:wait_for_commit(Box,1,10000) of
                    ok -> ok; Error -> error({missing_recovered_sequence,Error}) end,
                {ok,1} = First(17,18),
                {error,rejected} = Submit(<<"first">>,3),
                {ok,2} = Submit(<<"second">>,3),
                ok = parrot_outbox:wait_for_commit(Box,2,10000);
            "abandon" ->
                ok = file:write_file(filename:join(Root,"vm-ready"),<<>>),
                receive never -> ok end;
            "inspect" -> ok
        end,
        {ok,2,2} = parrot_outbox:status(Box),
        {error,invalid} = parrot_outbox:wait_for_commit(Box,3,100),
        ok = parrot_outbox:close(Box),
        ok = parrot_outbox:close(Box),
        {error,closed} = parrot_outbox:status(Box),
        case Phase of "inspect" -> offline(Open); _ -> ok end,
        halt(0)
    catch C:R:Stack -> io:format(standard_error,"~p:~p ~p~n",[C,R,Stack]),halt(1) end.

offline(Open) ->
    {ok,Box} = Open("offline","other"),
    %% Both requests have an invalid overlong ID. Only the second fits the
    %% BEAM reservation and reaches native input validation.
    Max = 16#1000000,
    Id = binary:copy(<<"x">>,Max-1-24),
    ParentId = <<1,1:128,1:64>>,
    parrot_trace:scope(ParentId,tell,fun() ->
        {error,capacity} = parrot_outbox:submit(Box,Id,<<"k">>,<<>>),
        {error,invalid} = parrot_outbox:submit(Box,binary:part(Id,0,byte_size(Id)-1),<<"k">>,<<>>)
    end),
    {ok,0,0} = parrot_outbox:status(Box),
    {ok,1} = parrot_outbox:submit(Box,<<16#e4,16#b8,16#80>>,<<"binary">>,<<0,3,0>>),
    {error,rejected} = parrot_outbox:submit(Box,<<16#e4,16#b8,16#80>>,<<"binary">>,<<0,3,1>>),
    Parent = self(),
    Pids = [spawn(fun() -> Parent ! {wait,parrot_outbox:wait_for_commit(Box,1,30000)} end) || _ <- lists:seq(1,64)],
    await_monitors(Box,Pids,erlang:monotonic_time(millisecond)+3000),
    {error,capacity} = parrot_outbox:wait_for_commit(Box,1,1000),
    {ok,1,0} = parrot_outbox:status(Box),
    ok = parrot_outbox:close(Box),
    [receive {wait,{error,closed}} -> ok after 1000 -> error(waiter_survived_close) end || _ <- lists:seq(1,64)].

await_monitors(Box,Pids,Deadline) ->
    {monitors,Monitors} = process_info(Box,monitors),
    case lists:all(fun(Pid) -> lists:member({process,Pid},Monitors) end,Pids) of
        true -> ok;
        false -> true = erlang:monotonic_time(millisecond) < Deadline,
                 timer:sleep(5), await_monitors(Box,Pids,Deadline)
    end.
