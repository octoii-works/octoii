#!/usr/bin/ruby --disable=gems
require 'json'
require 'socket'

home = ENV.fetch('HOME')
raise 'unexpected managed sandbox' unless ENV.fetch('TMPDIR') == home && Dir.pwd == home && (File.stat(home).mode & 0o777) == 0o700
raise 'unexpected subcommand' unless ARGV.shift == 'mcp'
options = ARGV.each_slice(2).to_h
owner = options.fetch('--owner-session')
raise 'unexpected managed arguments' unless options == {
  '--backend' => 'auto', '--max-response-bytes' => '131072', '--owner-session' => owner,
  '--artifact-dir' => File.join(home, 'artifacts'), '--screenshot-policy' => 'file-only',
  '--idempotency-store' => File.join(home, 'idempotency.json'), '--control-socket' => File.join(home, 'control.sock')
}
socket = UNIXServer.new(options.fetch('--control-socket'))
File.chmod(0o600, options.fetch('--control-socket'))
Thread.new do
  loop do
    client = socket.accept
    begin
      body = JSON.parse(client.read(client.read(4).unpack1('V')))
      raise 'unexpected envelope' unless body.fetch('type') == 'control' && body.fetch('id') == 1
      request = body.fetch('request')
      method = request.fetch('method')
      result = case method
               when 'close_session_tabs'
                 raise 'wrong owner' unless request.fetch('params').fetch('owner_session') == owner
                 File.write('closed', owner)
                 sleep(0.01) until File.exist?('allow-close')
                 {closed: 1}
               when 'passkey_list' then {credentials: []}
               when 'screencast_start' then {subscribed: true}
               else raise 'unexpected control method'
               end
      reply = JSON.generate(type: 'control_reply', id: 1, ok: true, result: result)
      client.write([reply.bytesize].pack('V') + reply)
      if method == 'screencast_start'
        event = JSON.generate(event: 'screencast_frame', frame: {})
        client.write([event.bytesize].pack('V') + event)
      end
    ensure
      client.close
    end
  end
end

STDOUT.sync = true
STDIN.each_line do |line|
  request = JSON.parse(line)
  next unless request.key?('id')
  result = case request.fetch('method')
           when 'initialize' then {protocolVersion: '2025-11-25', capabilities: {tools: {}}}
           when 'tools/list' then {tools: [{name: 'browser.observe', inputSchema: {type: 'object'}}]}
           when 'tools/call'
             probe = request.fetch('params').fetch('arguments')['probe']
             readable = probe && (File.read(probe) rescue 'denied')
             {structuredContent: {owner: owner, home: home, probe: readable}}
           else raise 'unexpected MCP method'
           end
  puts JSON.generate(jsonrpc: '2.0', id: request.fetch('id'), result: result)
end
