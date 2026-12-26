/// 独立于 Codable 的配置样本。复用映射的线路只保存 TCP 拨号点。
enum RouteJSON {
    private static let endpoint = """
    {"id":"exit","name":"原出口","serverName":"exit.test","caFile":"/fixture/ca.pem","tokenFile":"/fixture/client.token"}
    """
    private static let capture = #"{"mode":"manual","serviceIDs":[],"dnsProxy":false,"mtu":1280}"#
    private static let probes = """
    {"mode":"quick","connect":{"url":"https://probe.test/","expectedStatus":"200","expectedText":""},
     "http":{"url":"","expectedStatus":"200","expectedText":""},
     "socks":{"url":"","expectedStatus":"200","expectedText":""}}
    """
    private static let preferences = """
    {"launchAtLogin":false,"startOnOpen":false,"keepRunningOnQuit":true,
     "showMenuBar":false,"notifyOnUnexpectedExit":false,"appearance":"dark"}
    """
    static let uuMapping = """
    {"id":"u","name":"映射甲","endpointID":"exit","transport":"tcp",
     "dialHost":"192.0.2.12","dialPort":"40512"}
    """
    static let cloudflareMapping = """
    {"id":"c","name":"映射乙","endpointID":"exit","transport":"tcp",
     "dialHost":"127.0.0.1","dialPort":"57725"}
    """
    static let tcp = """
    {"id":"t","name":"Cloudflare 与 UU","endpointID":"exit","transport":"tcp","dialHost":"exit.test","dialPort":"57723"}
    """
    static let uu = """
    {"id":"device","name":"设备","endpointID":"exit","transport":"uuRemote","dialHost":"127.0.0.1","dialPort":"",
     "uu":{"deviceID":"linux-device","deviceName":"书房","host":"::1","port":"57723"}}
    """
    static let cloudflare = """
    {"id":"edge","name":"隧道","endpointID":"exit","transport":"cloudflare","dialHost":"127.0.0.1",
     "dialPort":"","hostname":"edge.test"}
    """

    static func config(selected: String, port: String, seconds: String = "16.125", portable: Bool = false) -> String {
        let identity = portable
            ? #"{"id":"exit","name":"原出口","serverName":"exit.test","caFile":"","tokenFile":"","requiresPrivateCA":true}"#
            : endpoint
        let routes = portable ? [uuMapping, cloudflareMapping, tcp] : [uuMapping, cloudflareMapping, tcp, uu, cloudflare]
        return """
        {"proxy":{"listenHost":"127.0.0.1","listenPort":"\(port)"},
         "limits":{"connectSeconds":"\(seconds)","heartbeatSeconds":"90","stallSeconds":"300","maxConnections":"1024"},
         "endpoints":[\(identity)],"routes":[\(routes.joined(separator: ","))],"selectedRouteID":"\(selected)",
         "probes":\(probes),"preferences":\(preferences),"capture":\(capture),
         "policy":{"mode":"custom","defaultAction":"proxy","unknownAction":"auto","rules":[
           {"id":"rule","enabled":true,"type":"domain","value":"api.test","action":"proxy",
            "endpointID":"exit","routeID":"\(selected)"}
         ]},"routePolicy":"locked","routePolicies":{"wifi":"preferUU","wired":"preferCloudflare"},
         "dnsServers":["192.0.2.53"],"bypass":[]}
        """
    }

    static func wizard(_ route: String, fixedProxy: Bool) -> String {
        """
        {"step":3,"endpoint":\(endpoint),"route":\(route),"proxy":{"listenHost":"127.0.0.1","listenPort":"54500"},
         "probes":\(probes),"capture":\(capture),"bypass":[],"fixedProxy":\(fixedProxy)}
        """
    }
}
