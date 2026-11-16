import net from 'node:net';import crypto from 'node:crypto';
export class Rpc {
 constructor(cookie,port){this.port=port;this.base=`http://127.0.0.1:${port}`;this.cookie=cookie;this.pending=new Map();this.notes=[];this.seq=0;this.buffer=Buffer.alloc(0);this.upgraded=false;}
 async connect(){
  await new Promise((resolve,reject)=>{
   const s=this.socket=net.connect(this.port,'127.0.0.1');
   s.on('error',reject);s.on('connect',()=>s.write('GET /rpc HTTP/1.1\r\nHost: 127.0.0.1:'+this.port+'\r\nOrigin: '+this.base+'\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: '+crypto.randomBytes(16).toString('base64')+'\r\nSec-WebSocket-Protocol: harness.rpc.v1\r\nCookie: '+this.cookie+'\r\n\r\n'));
   s.on('data',chunk=>{this.buffer=Buffer.concat([this.buffer,chunk]);if(!this.upgraded){const end=this.buffer.indexOf('\r\n\r\n');if(end<0)return;const header=this.buffer.subarray(0,end).toString();if(!header.startsWith('HTTP/1.1 101')){reject(Error('WebSocket upgrade failed'));return;}this.buffer=this.buffer.subarray(end+4);this.upgraded=true;resolve();}this.parse();});
  });
  return this.call('initialize',{client:{name:'w16d-walk',version:'1'},protocol:{major:1,min_minor:0,max_minor:0},features:['ephemeral_blocks_v1'],client_instance_id:crypto.randomUUID()});
 }
 parse(){while(this.buffer.length>=2){const b=this.buffer;let n=b[1]&127;let h=2;if(n===126){if(b.length<4)return;n=b.readUInt16BE(2);h=4;}else if(n===127){if(b.length<10)return;n=Number(b.readBigUInt64BE(2));h=10;}if(b.length<h+n)return;const opcode=b[0]&15;const body=b.subarray(h,h+n);this.buffer=b.subarray(h+n);if(opcode===8){this.socket.end();return;}if(opcode===9){this.frame(body,10);continue;}if(opcode===1){this.fragments=[body];}else if(opcode===0){this.fragments.push(body);}else continue;if(b[0]&128){const msg=JSON.parse(Buffer.concat(this.fragments).toString());if(msg.id){const p=this.pending.get(msg.id);if(p){clearTimeout(p.timer);this.pending.delete(msg.id);msg.error?p.reject(Error(msg.error.message)):p.resolve(msg.result);}}else this.notes.push(msg);}}}
 frame(body,opcode=1){const n=body.length;const header=Buffer.alloc(n<126?2:n<65536?4:10);header[0]=128|opcode;if(n<126)header[1]=128|n;else if(n<65536){header[1]=254;header.writeUInt16BE(n,2);}else{header[1]=255;header.writeBigUInt64BE(BigInt(n),2);}const mask=crypto.randomBytes(4);const payload=Buffer.from(body);for(let i=0;i<n;i++)payload[i]^=mask[i%4];this.socket.write(Buffer.concat([header,mask,payload]));}
 call(method,params={}){const id='live-'+(++this.seq);return new Promise((resolve,reject)=>{const timer=setTimeout(()=>{this.pending.delete(id);reject(Error('RPC timeout: '+method));},60000);this.pending.set(id,{resolve,reject,timer});this.frame(Buffer.from(JSON.stringify({jsonrpc:'2.0',id,method,params})));});}
 mutate(method,params={}){return this.call(method,{...params,command:{id:crypto.randomUUID(),created_at_ms:Date.now()}});}
 close(){this.socket?.destroy();for(const p of this.pending.values()){clearTimeout(p.timer);p.reject(Error('closed'));}this.pending.clear();}
}
