import Dispatch
import NetworkExtension

@main
enum NetworkService {
    static func main() {
        NEProvider.startSystemExtensionMode()
        dispatchMain()
    }
}
