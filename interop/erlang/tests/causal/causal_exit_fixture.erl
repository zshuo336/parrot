%% SPDX-License-Identifier: AGPL-3.0-only
-module(causal_exit_fixture).
-behaviour(otel_exporter_traces).
-include_lib("opentelemetry/include/otel_span.hrl").
-export([run/0, parrot_init/1, parrot_service/3, init/1, export/3, shutdown/1]).

run() ->
    Dir = os:getenv("PARROT_ERLANG_CAUSAL_RECEIPT"),
    ok = application:load(opentelemetry),
    ok = application:set_env(opentelemetry, sampler, always_on),
    ok = application:set_env(opentelemetry, processors,
        [{otel_simple_processor, #{exporter => {?MODULE, Dir}}}]),
    {ok, _} = application:ensure_all_started(opentelemetry),
    ok = parrot_trace:set_tracer(otel_tracer_provider:get_tracer(?MODULE, undefined, undefined)),
    {ok, Port} = parrot_gw:start(0, {127,0,0,1}, fun parrot_gw:service/3),
    ok = parrot_component_runtime:ensure(self()),
    Path = <<"/user/exit">>,
    {deployed,[Path]} = parrot_component_runtime:deploy(<<"exit">>, <<"1">>, [Path],
        fun() -> ?MODULE end, <<>>),
    publish(Dir, "ready.json", #{port => Port, pid => list_to_integer(os:getpid())}),
    wait_for(Dir, "stop"),
    {drained_reply,1,0} = parrot_gw:admin_drain(Path, 5000),
    ok = application:stop(opentelemetry),
    halt(0).

parrot_init(_) -> {ok, os:getenv("PARROT_ERLANG_CAUSAL_RECEIPT")}.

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
shutdown(_) -> ok.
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
