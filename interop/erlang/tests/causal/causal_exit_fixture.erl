%% SPDX-License-Identifier: AGPL-3.0-only
-module(causal_exit_fixture).
-behaviour(otel_exporter_traces).
-include_lib("opentelemetry/include/otel_span.hrl").
-export([run/0, check_shutdown_queue/0, parrot_init/1, parrot_service/3, init/1, export/3, shutdown/1]).

run() ->
    Dir = os:getenv("PARROT_ERLANG_CAUSAL_RECEIPT"),
    case os:getenv("PARROT_EXIT_PHASE") of
        Cli when Cli =:= "sigterm"; Cli =:= "stop-gateway" ->
            R = parrot_trace_batch:new_receipt(),
            Config = #{exporter => {?MODULE,{Dir,R}},receipt => R,scheduled_delay_ms => 10},
            start_sdk({parrot_trace_batch,Config}),
            Main = self(),
            spawn_link(fun() ->
                until(fun() -> is_pid(whereis(parrot_gw_lease_owner)) end,5000),
                deploy(Main),
                publish(Dir,"ready.json",#{pid => list_to_integer(os:getpid())}),
                wait_for(Dir,"request-stop"), Main ! stop_gateway
            end),
            parrot_gw:main(["0","listen=127.0.0.1"]);
        _ -> embedded(Dir)
    end.

start_sdk(Processor) ->
    ok = application:load(opentelemetry),
    ok = application:set_env(opentelemetry, sampler, always_on),
    ok = application:set_env(opentelemetry, processors,[Processor]),
    {ok, _} = application:ensure_all_started(opentelemetry),
    ok = parrot_trace:set_tracer(otel_tracer_provider:get_tracer(?MODULE, undefined, undefined)).

embedded(Dir) ->
    start_sdk({otel_simple_processor, #{exporter => {?MODULE, Dir}}}),
    {ok, Port} = parrot_gw:start(0, {127,0,0,1}, fun parrot_gw:service/3),
    Path = deploy(self()),
    publish(Dir, "ready.json", #{port => Port, pid => list_to_integer(os:getpid())}),
    wait_for(Dir, "stop"),
    {drained_reply,1,0} = parrot_gw:admin_drain(Path, 5000),
    ok = application:stop(opentelemetry),
    halt(0).

deploy(Owner) ->
    ok = parrot_component_runtime:ensure(Owner),
    Path = <<"/user/exit">>,
    {deployed,[Path]} = parrot_component_runtime:deploy(<<"exit">>, <<"1">>, [Path],
        fun() -> ?MODULE end, <<>>),
    Path.

check_shutdown_queue() ->
    parrot_gw:admin_init(),
    First = deploy(self()),
    [{_,_,_,{owned,_,Entries}}] = ets:lookup(parrot_admin_components,<<"exit">>),
    Root = self(),
    spawn_link(fun() ->
        Result = try parrot_component_runtime:invoke(maps:get(First,Entries),<<"block">>,Root)
                 catch error:component_stopped -> component_stopped end,
        Root ! {invoked,Result}
    end),
    receive entered -> ok after 3000 -> error(handler_did_not_enter) end,
    Load = fun() -> Root ! {loading,self()}, receive proceed -> ?MODULE end end,
    Second = <<"/user/queued">>,
    spawn_link(fun() -> Root ! {deployed,parrot_component_runtime:deploy(<<"queued">>,<<"1">>,
                                                 [Second],Load,<<>>)} end),
    Loader = receive {loading,P} -> P after 3000 -> error(deployment_did_not_enter) end,
    spawn_link(fun() -> Root ! {retired,parrot_component_runtime:shutdown(0)} end),
    until(fun() -> maps:get(closing,sys:get_state(parrot_component_runtime),false) end,3000),
    {error,component_management_stopped} = parrot_component_runtime:deploy(<<"late">>,<<"1">>,
                                                             [<<"/user/late">>],Load,<<>>),
    Loader ! proceed,
    receive {deployed,{deployed,[Second]}} -> ok after 3000 -> error(deployment_not_finished) end,
    receive {retired,{retired,D,A}} when D+A=:=2, A>=1 -> ok after 3000 -> error(missing_aborted_receipt) end,
    receive {invoked,component_stopped} -> ok after 3000 -> error(missing_stop_error) end,
    [] = ets:tab2list(parrot_admin_components),
    io:format("SHUTDOWN-QUEUE-PASS~n").

parrot_init(_) -> {ok, os:getenv("PARROT_ERLANG_CAUSAL_RECEIPT")}.

parrot_service(<<"block">>, Test, _) when is_pid(Test) ->
    Test ! entered, receive after infinity -> error(unreachable) end;
parrot_service(Key, <<Id>>, Dir) ->
    <<1,Trace:16/binary,Span:8/binary>> = parrot_trace:current(),
    Row = #{id => Id, trace => hex(Trace), span => hex(Span)},
    append(Dir, "business.jsonl", Row#{event => entered}),
    Phase = os:getenv("PARROT_EXIT_PHASE"),
    case {Id,Phase} of
        {7,"kill-after"} -> ok;
        {7,_} -> barrier(Dir, Row);
        _ -> ok
    end,
    append(Dir, "business.jsonl", Row#{event => committed}),
    case {Id,Phase} of {7,"kill-after"} -> barrier(Dir, Row); _ -> ok end,
    {reply, {Key, iolist_to_binary(json:encode(Row))}, Dir}.

barrier(Dir, Row) ->
    #{connections := 1} = parrot_gw:admin_metrics(),
    publish(Dir, "barrier.json", Row),
    wait_for(Dir, "release"),
    %% The connection supervisor has joined its workers before this lease retires.
    until(fun() -> maps:get(connections, parrot_gw:admin_metrics()) =:= 0 end, 5000).

init(Dir) -> {ok,Dir}.
shutdown({Dir,R}) -> publish(Dir,"sdk-closed.json",parrot_trace_batch:snapshot(R));
shutdown(_) -> ok.
export(Table, Resource, {Dir,_}) ->
    case lists:any(fun(#span{trace_id=T}) -> <<T:128>> =:= binary:copy(<<7>>,16) end,ets:tab2list(Table)) of
        true -> publish(Dir,"awaiting-confirmation.json",#{}),wait_for(Dir,"confirm");
        false -> ok
    end,
    export(Table,Resource,Dir);
export(Table, _Resource, Dir) ->
    lists:foreach(fun(#span{trace_id=T,span_id=S,parent_span_id=P,end_time=End,attributes=Attrs}) ->
        true = End =/= undefined,
        Outcome = maps:get(<<"parrot.outcome">>, otel_attributes:map(Attrs)),
        append(Dir, "export.jsonl", #{trace => hex(<<T:128>>), span => hex(<<S:64>>),
            parent => hex(<<P:64>>), outcome => Outcome})
    end, ets:tab2list(Table)),
    ok.

hex(Bytes) -> string:lowercase(binary:encode_hex(Bytes)).
append(Dir, Name, Row) ->
    ok = file:write_file(filename:join(Dir,Name), [json:encode(Row), $\n], [append,sync]).
publish(Dir, Name, Row) ->
    Path = filename:join(Dir,Name),
    ok = file:write_file(Path ++ ".tmp", json:encode(Row), [exclusive]),
    ok = file:rename(Path ++ ".tmp", Path).
wait_for(Dir, Name) ->
    until(fun() -> filelib:is_file(filename:join(Dir,Name)) end, 30000).
until(Check, Remaining) when Remaining > 0 ->
    case Check() of true -> ok; false -> timer:sleep(10), until(Check, Remaining - 10) end;
until(_, _) -> erlang:error(barrier_timeout).
