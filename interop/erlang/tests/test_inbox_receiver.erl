%% SPDX-License-Identifier: AGPL-3.0-only
-module(test_inbox_receiver).
-export([run/0]).

run() ->
    try
        [Program,Root,Phase] = init:get_plain_arguments(),
        Opts = #{directory=>filename:join(Root,"inbox"),node=>"cpp.test",bind=>"127.0.0.1:0",
                 path=>"/counter",tls=>filename:join(Root,"tls"),grants=>["spare.test","rust.test"],
                 initial=><<0>>,max_state=>1},
        Owner = self(),
        Fun = fun(State,Message) -> transition(Root,Phase,Owner,State,Message) end,
        {ok,Box,Port} = parrot_inbox:open(Program,Opts,Fun),
        persistent_term:put(box,Box),
        Expected = case Phase of
            "commit" -> {ok,0,<<0>>}; "admit" -> {ok,0,<<0>>};
            "inspect" -> {ok,2,<<10>>}; _ -> {ok,1,<<7>>}
        end,
        Expected = parrot_inbox:snapshot(Box),
        case Phase of "inspect" -> ok; _ -> publish(Root,"port",integer_to_binary(Port)) end,
        case Phase of
            "commit" ->
                wait(fun() -> parrot_inbox:snapshot(Box) =:= {ok,1,<<7>>} end),
                crash(Program,Root,Box);
            "admit" ->
                wait(fun() -> filelib:is_file(filename:join(Root,"disconnected")) end),
                {ok,0,<<0>>} = parrot_inbox:snapshot(Box),
                crash(Program,Root,Box);
            "inspect" -> ok;
            _ ->
                wait(fun() -> {ok,Revision,_} = parrot_inbox:snapshot(Box), Revision >= 2 end),
                {ok,2,<<10>>} = parrot_inbox:snapshot(Box),
                publish(Root,"checked-state",<<>>),
                receive {closing,Worker} ->
                    Mon = monitor(process,Worker),
                    wait(fun() -> filelib:is_file(filename:join(Root,"finish")) end),
                    ok = parrot_inbox:close(Box),
                    receive {'DOWN',Mon,process,Worker,killed} -> ok after 2000 -> error(callback_survived_close) end
                end,
                false = filelib:is_file(filename:join(Root,"guest-called")),
                [true = filelib:is_file(filename:join(Root,"bad-"++integer_to_list(N))) || N <- lists:seq(1,4)]
        end,
        ok = parrot_inbox:close(Box),
        {error,closed} = parrot_inbox:snapshot(Box),
        halt(0)
    catch C:R:Stack -> io:format(standard_error,"~p:~p ~p~n",[C,R,Stack]), halt(1) end.

transition(Root,_,_,_,#{source:=Source}) when Source =/= <<"rust.test">> ->
    publish(Root,"guest-called",<<>>), error(unexpected_guest);
transition(Root,_,_,_,#{session:= <<"bad-transition">>,payload:= <<N>>}) ->
    publish(Root,"bad-"++integer_to_list(N),<<>>),
    case N of 1 -> undefined; 2 -> <<99,99>>; 3 -> error(refused); 4 -> exit(self(),kill) end;
transition(Root,_,Owner,_,#{session:= <<"closing">>}) ->
    Box = persistent_term:get(box),
    {error,in_transition} = parrot_inbox:close(Box),
    {ok,2,<<10>>} = parrot_inbox:snapshot(Box),
    Owner ! {closing,self()},
    publish(Root,"closing-handler",<<>>),
    receive never -> <<99>> end;
transition(Root,Phase,_,<<Previous>>,#{receiver:= <<"cpp.test">>,path:= <<"/counter">>,
            type_key:= <<"counter:add">>,session:= <<"ledger">>,sequence:=Seq,payload:= <<N>>}) ->
    case {Phase,Seq} of
        {"commit",1} ->
            publish(Root,"in-handler",<<>>),
            wait(fun() -> filelib:is_file(filename:join(Root,"disconnected")) end);
        {"admit",1} ->
            publish(Root,"in-handler",<<>>),
            receive never -> ok end;
        {"recover-admit",1} ->
            false = filelib:is_file(filename:join(Root,"port"));
        {"recover-admit",2} -> ok;
        {"recover",2} -> ok
    end,
    <<(Previous+N)>>.

crash(Program,Root,Box) ->
    Mon = monitor(process,Box),
    [P] = [Native || Native <- erlang:ports(), erlang:port_info(Native,name) =:= {name,Program}],
    {os_pid,Pid} = erlang:port_info(P,os_pid),
    publish(Root,"crash-ready",integer_to_binary(Pid)),
    receive {'DOWN',Mon,process,Box,_} -> halt(86) end.

publish(Root,Name,Bytes) ->
    File = filename:join(Root,Name),
    ok = file:write_file(File++".tmp",Bytes),
    ok = file:rename(File++".tmp",File).
wait(Check) ->
    case Check() of true -> ok; false -> timer:sleep(5), wait(Check) end.
