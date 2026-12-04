%% SPDX-License-Identifier: AGPL-3.0-only
-module(parrot_trace_queue).
-behaviour(gen_server).
-include_lib("opentelemetry/include/otel_span.hrl").
-export([start_link/1, offer/2, force_flush/1]).
-export([init/1, handle_call/3, handle_cast/2, handle_info/2, terminate/2]).

-record(state, {queue, receipt, resource, exporter_config, exporter,
                delay, timeout, active = undefined, flush_pending = false}).

start_link(Config = #{receipt := R}) ->
    Limit = maps:get(max_queue_size, Config, 2048),
    true = Limit =:= infinity orelse (is_integer(Limit) andalso Limit >= 0),
    Name = {global,{parrot_trace_batch,node(),R}},
    case gen_server:start_link(Name, ?MODULE, Config, []) of
        {ok,Pid} ->
            Table = gen_server:call(Pid, queue),
            {ok,Pid,Config#{queue=>Table, limit=>Limit, server=>Name}};
        Error -> Error
    end.

offer(Span, #{queue:=Table, limit:=Limit, server:=Name}) ->
    try insert_span(Table, Limit, Span)
    catch error:badarg -> insert_after_restart(Name, Table, Limit, Span) end.

%% Existing tracers retain the original SDK config across a supervised restart.
insert_after_restart(Name, Old, Limit, Span) ->
    case ets:info(Old) of
        undefined ->
            try gen_server:call(Name, queue, 1000) of
                New -> try insert_span(New, Limit, Span) catch error:badarg -> false end
            catch exit:_ -> false end;
        _ -> false
    end.

insert_span(_, 0, _) -> false;
insert_span(Table, infinity, Span) -> ets:insert(Table, {make_ref(),Span});
insert_span(Table, Limit, Span) ->
    Slot = erlang:unique_integer([positive]) rem Limit,
    claim_slot(Table, Slot, Limit, Limit, Span).

%% At most Limit distinct keys can exist, even with simultaneous producers.
claim_slot(Table, Slot, Limit, Left, Span) ->
    case ets:insert_new(Table, {Slot,Span}) of
        true -> true;
        false when Left =:= 1 -> false;
        false ->
            ets:info(Table,size) < Limit andalso
                claim_slot(Table, (Slot+1) rem Limit, Limit, Left-1, Span)
    end.

force_flush(#{server:=Name}) -> gen_server:cast(Name, flush).

init(#{exporter:=Config, receipt:=R}=Opts) ->
    process_flag(trap_exit,true),
    Queue = ets:new(?MODULE,[set,protected,{write_concurrency,true}]),
    Resource = case maps:find(resource,Opts) of
        {ok,Value} -> Value;
        error -> otel_resource_detector:get_resource()
    end,
    Delay = maps:get(scheduled_delay_ms,Opts,5000),
    Timeout = maps:get(exporting_timeout_ms,Opts,30000),
    schedule_tick(Delay),
    {ok,ensure_exporter(#state{queue=Queue,receipt=R,resource=Resource,
                               exporter_config=Config,delay=Delay,timeout=Timeout})}.

ensure_exporter(S=#state{exporter=undefined,exporter_config=Config,queue=Queue}) ->
    case otel_exporter_traces:init(Config) of
        {_,_}=Exporter -> ets:setopts(Queue,{protection,public}), S#state{exporter=Exporter};
        _ -> S
    end;
ensure_exporter(S) -> S.

schedule_tick(infinity) -> ok;
schedule_tick(Delay) -> erlang:send_after(Delay,self(),tick).

handle_call(queue, _From, S) -> {reply,S#state.queue,S}.
handle_cast(flush, S) -> {noreply,flush(ensure_exporter(S))}.
handle_info(tick, S) ->
    schedule_tick(S#state.delay),
    {noreply,flush(ensure_exporter(S))};
handle_info({timeout,Timer,export}, S=#state{active={Pid,_,Timer,_}}) ->
    exit(Pid,kill),
    {noreply,S};
handle_info({'DOWN',Mon,process,Pid,_}, S=#state{active={Pid,Mon,Timer,Batch}}) ->
    cancel_timeout(Timer),
    ets:delete(Batch),
    Ready = S#state{active=undefined,flush_pending=false},
    case S#state.flush_pending of
        true -> {noreply,flush(Ready)};
        false -> {noreply,Ready}
    end;
handle_info(_, S) -> {noreply,S}.

flush(S=#state{exporter=undefined}) -> S;
flush(S=#state{active=Active}) when Active =/= undefined -> S#state{flush_pending=true};
flush(S=#state{queue=Queue,receipt=R,resource=Resource,exporter=Exporter,timeout=Timeout}) ->
    %% Snapshot occupied keys once. Each slot taken can immediately accept a new span.
    case ets:select(Queue,[{{'$1','_'},[],['$1']}]) of
        [] -> S;
        Keys ->
            Batch = ets:new(?MODULE,[duplicate_bag,{keypos,#span.instrumentation_scope}]),
            lists:foreach(fun(Key) ->
                [{_,Span}] = ets:take(Queue,Key),
                ets:insert(Batch,Span)
            end,Keys),
            {Pid,Mon} = spawn_opt(fun() ->
                try parrot_trace_batch:export(Batch,Resource,{R,Exporter})
                catch Class:_ -> logger:warning("Parrot span exporter raised ~p",[Class]) end
            end,[link,monitor]),
            Timer = case Timeout of
                infinity -> undefined;
                _ -> erlang:start_timer(Timeout,self(),export)
            end,
            S#state{active={Pid,Mon,Timer,Batch}}
    end.

cancel_timeout(undefined) -> ok;
cancel_timeout(Timer) -> erlang:cancel_timer(Timer).

terminate(_, S=#state{queue=Queue,exporter=Exporter}) ->
    ets:setopts(Queue,{protection,protected}),
    finish_batch(S#state.active),
    Last = flush(S#state{active=undefined,flush_pending=false}),
    finish_batch(Last#state.active),
    otel_exporter_traces:shutdown(Exporter).

finish_batch(undefined) -> ok;
finish_batch({Pid,Mon,Timer,Batch}) ->
    receive
        {'DOWN',Mon,process,Pid,_} -> ok;
        {timeout,Timer,export} ->
            exit(Pid,kill),
            receive {'DOWN',Mon,process,Pid,_} -> ok end
    end,
    cancel_timeout(Timer),
    ets:delete(Batch).
