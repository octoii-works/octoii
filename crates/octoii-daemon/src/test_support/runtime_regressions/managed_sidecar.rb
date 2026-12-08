#!/usr/bin/ruby --disable=gems
require 'json'
require 'socket'

home = ENV.fetch('HOME')
raise 'unexpected managed sandbox' unless ENV.fetch('TMPDIR') == home && Dir.pwd == home && (File.stat(home).mode & 0o777) == 0o700
raise 'unexpected subcommand' unless ARGV.shift == 'mcp'
options = ARGV.each_slice(2).to_h
owner = options.fetch('--owner-session')
fd = Integer(options.delete('--control-fd'))
options.delete('--browser-bin')
raise 'unexpected managed arguments' unless fd > 2 && options == {
  '--backend' => 'host', '--max-response-bytes' => '131072', '--owner-session' => owner,
  '--chromium-sandbox' => 'external', '--passkey-vault' => 'external',
  '--artifact-dir' => File.join(home, 'artifacts'), '--screenshot-policy' => 'file-only',
  '--download-dir' => File.join(home, 'downloads'), '--idempotency-store' => File.join(home, 'idempotency.json')
}
client = UNIXSocket.for_fd(fd)
send_frame = ->(value) do
  body = JSON.generate(value)
  client.write([body.bytesize].pack('V') + body)
end
Thread.new do
  deferred = nil
  while (prefix = client.read(4))
    body = JSON.parse(client.read(prefix.unpack1('V')))
    id = body.fetch('id')
    raise 'unexpected envelope' unless body.fetch('type') == 'control' && id > 0
    request = body.fetch('request')
    method = request.fetch('method')
    result = case method
             when 'close_session_tabs'
               raise 'wrong owner' unless request.fetch('params').fetch('owner_session') == owner
               File.write('closed', owner)
               sleep(0.01) until File.exist?('allow-close')
               {closed: 1}
             when 'inspect_forms'
               deferred = id
               File.write('await-register', '')
               next
             when 'screencast_start', 'subscribe_audit' then {subscribed: true}
             when 'screencast_stop', 'secret_fill' then nil
             when 'passkey_register'
               send_frame.call(event: 'audit', audit: {action: 'passkey_register'})
               {meta: {credential_id_b64url: 'fixture-id'}, private_key_pkcs8_b64: 'fixture-key'}
             when 'passkey_assert'
               material = request.fetch('params').fetch('credential')
               raise 'wrong passkey material' unless material.fetch('private_key_pkcs8_b64') == 'fixture-key'
               material.fetch('meta')
             else raise 'unexpected control method'
             end
    send_frame.call(type: 'control_reply', id: id, ok: true, result: result)
    if method == 'screencast_start'
      send_frame.call(event: 'screencast_frame', frame: {})
    elsif method == 'passkey_register' && deferred
      send_frame.call(type: 'control_reply', id: deferred, ok: true, result: {forms: []})
      deferred = nil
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
             {structuredContent: {owner: owner, home: home, probe: readable, fd: fd}}
           else raise 'unexpected MCP method'
           end
  puts JSON.generate(jsonrpc: '2.0', id: request.fetch('id'), result: result)
end
