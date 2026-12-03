%% SPDX-License-Identifier: AGPL-3.0-only
-module(parrot_tls_runtime).
-behaviour(gen_server).
-export([start/2, acquire/2, release/1]).
-export([init/1, handle_call/3, handle_cast/2, handle_info/2, terminate/2, code_change/3]).
%% The signal handler only forwards events; TLS I/O never runs on erl_signal_server.
-export([handle_event/2, handle_call/2]).

-record(state, {load, security, epoch, active = #{}, retiring = #{}, pending = false}).

start(Security, Load) ->
    {ok, Owner} = gen_server:start_link(?MODULE, {owner, Security, Load}, []),
    {live_tls, Owner, current}.

acquire({live_tls, Owner, Expected}, Raw) ->
    case gen_server:call(Owner, {attach, Expected, Raw}, infinity) of
        {ok, Epoch, Ref, Security} -> {Security, {live_tls, Owner, Epoch}, {Owner, Ref}};
        retired -> erlang:error(retired_tls_credentials)
    end.

release({Owner, Ref}) -> gen_server:cast(Owner, {release, Ref}).

init({owner, Security, Load}) ->
    case os:type() of
        {unix, _} ->
            ok = gen_event:add_sup_handler(erl_signal_server, {?MODULE, self()}, {signal, self()}),
            ok = os:set_signal(sighup, handle);
        _ -> ok
    end,
    {ok, #state{load=Load, security=Security, epoch=make_ref()}};
init({signal, Owner}) -> {ok, {signal, Owner}}.

handle_event(sighup, {signal, Owner}=State) ->
    gen_server:cast(Owner, reload), {ok, State};
handle_event(_, State) -> {ok, State}.
handle_call(_, State) -> {ok, unsupported, State}.

handle_call({attach, Expected, Raw}, {Pid, _}, #state{epoch=Epoch, active=Active}=State)
  when Expected =:= current; Expected =:= Epoch ->
    Ref = erlang:monitor(process, Pid),
    {reply, {ok, Epoch, Ref, State#state.security}, State#state{active=Active#{Ref => Raw}}};
handle_call({attach, _, _}, _, State) -> {reply, retired, State}.

handle_cast({release, Ref}, State) ->
    erlang:demonitor(Ref, [flush]),
    {noreply, released(Ref, State)};
handle_cast(reload, #state{retiring=Old}=State) when map_size(Old) > 0 ->
    {noreply, State#state{pending=true}};
handle_cast(reload, #state{load=Load, security=Previous, active=Active}=State) ->
    Result = try
        Candidate = Load(),
        ok = parrot_tls_crl:successor(maps:get(crl_versions, Previous), maps:get(crl_versions, Candidate)),
        {ok, Candidate}
    catch _:_ -> invalid end,
    case Result of
        invalid ->
            io:format(standard_error, "[erl-gw] mTLS credential reload rejected~n", []),
            {noreply, State};
        {ok, Next} ->
            maps:foreach(fun(_, Raw) -> gen_tcp:close(Raw) end, Active),
            Updated = State#state{security=Next, epoch=make_ref(), active=#{}, retiring=Active},
            {noreply, finish_reload(Updated)}
    end.

handle_info({'DOWN', Ref, process, _, _}, #state{}=State) -> {noreply, released(Ref, State)};
handle_info({gen_event_EXIT, _, Reason}, #state{}=State) -> {stop, {signal_handler_exit, Reason}, State};
handle_info(_, {signal, _}=State) -> {ok, State};
handle_info(_, State) -> {noreply, State}.

released(Ref, #state{active=Active, retiring=Old}=State) ->
    case maps:is_key(Ref, Old) of
        true -> finish_reload(State#state{retiring=maps:remove(Ref, Old)});
        false -> State#state{active=maps:remove(Ref, Active)}
    end.

finish_reload(#state{retiring=Old}=State) when map_size(Old) > 0 -> State;
finish_reload(State) ->
    io:format(standard_error, "[erl-gw] mTLS credentials reloaded~n", []),
    case State#state.pending of true -> gen_server:cast(self(), reload); false -> ok end,
    State#state{pending=false}.

terminate(_, _) -> ok.
code_change(_, State, _) -> {ok, State}.
